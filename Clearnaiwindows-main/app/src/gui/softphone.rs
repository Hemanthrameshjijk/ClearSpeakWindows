//! The phone card: ClearSpeak's softphone in the small window, beside the voice card (the header icon switches
//! between them). Dial pad, incoming call, in call, call ended and offline screens; sheets for the accent, transfer,
//! keypad and the Eyebeam extras (More); the Calls & contacts panel (history, contacts with colleague status, the
//! live call form); the agent's settings page and the password-protected admin page. Also the incoming-call pop-up.
//!
//! The phone runs in the engine (`phone_host`); this only shows `PhoneUi::snap` and sends commands, through
//! `phone::update` like the Phone tab of the full window.

use super::phone::{consult_line, Filter, Page, PanelTab, PhoneMsg, Sheet, ENDED_FOR};
use super::style::{self, button as btn};
use super::tabs::{self, glyph_icon as glyph, ChipKind};
use super::{icons, MainState, Message};
use crate::license_gate::{locked_or, Mode};
use crate::ui_logic::Tab;
use iced::widget::{button, column, container, mouse_area, opaque, progress_bar, row, scrollable, slider, space, stack, text, text_input, toggler};
use iced::{Alignment, Border, Color, Element, Length};
use sip_phone::{CallRecord, Direction, LineSnap, LineState, Presence, RegState};
use std::time::Instant;

/// The phone card's width; the Calls & contacts panel takes the rest of the window.
pub const CARD_WIDTH: f32 = 388.0;
pub const PANEL_WIDTH: f32 = 352.0;

fn m(p: PhoneMsg) -> Message {
    Message::Phone(p)
}

fn bold() -> iced::Font {
    iced::Font { weight: iced::font::Weight::Bold, ..iced::Font::DEFAULT }
}

const fn rgb(v: u32) -> Color {
    Color::from_rgb(((v >> 16) & 0xFF) as f32 / 255.0, ((v >> 8) & 0xFF) as f32 / 255.0, (v & 0xFF) as f32 / 255.0)
}

const GREEN: Color = rgb(0x1E9E5A);
const RED: Color = rgb(0xD93A2B);

/// Soft tints for the round history icons and the badges: (background, foreground).
fn tint(dark: bool, kind: ChipKind) -> (Color, Color) {
    match (kind, dark) {
        (ChipKind::Ok, false) => (rgb(0xE5F6EE), rgb(0x1A6A44)),
        (ChipKind::Ok, true) => (rgb(0x0E3324), rgb(0x6FDCA5)),
        (ChipKind::Warn, false) => (rgb(0xFFF4DC), rgb(0x8A5A00)),
        (ChipKind::Warn, true) => (rgb(0x33260A), rgb(0xF5C76A)),
        (ChipKind::Off, false) => (rgb(0xEAF1FF), rgb(0x2563EB)),
        (ChipKind::Off, true) => (rgb(0x2A3355), rgb(0x8EA0FF)),
        (ChipKind::Bad, false) => (rgb(0xFDECEA), rgb(0xA1231B)),
        (ChipKind::Bad, true) => (rgb(0x3D1517), rgb(0xFF8F85)),
    }
}

/// A round button: `size` across, filled with `bg`, the icon in `fg`.
fn round<'a>(icon: &'static [u8], size: f32, bg: Color, fg: Color, msg: Option<Message>) -> Element<'a, Message> {
    let b = button(container(glyph(icon, size * 0.4, fg)).center_x(Length::Fill).center_y(Length::Fill))
        .width(size)
        .height(size)
        .padding(0)
        .style(move |_, status| button::Style {
            background: Some(
                match status {
                    button::Status::Hovered | button::Status::Pressed => Color { a: bg.a * 0.85, ..bg },
                    button::Status::Disabled => Color { a: bg.a * 0.5, ..bg },
                    _ => bg,
                }
                .into(),
            ),
            border: Border { radius: (size / 2.0).into(), ..Default::default() },
            ..Default::default()
        });
    match msg {
        Some(msg) => b.on_press(msg).into(),
        None => b.into(),
    }
}

/// A round control with its label under it (Mute, Hold, ...); tinted blue while `on`.
fn control<'a>(state: &MainState, icon: &'static [u8], label: &'static str, on: bool, msg: Message) -> Element<'a, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let (bg, fg) = if on { (t.primary_soft, t.primary) } else { (t.soft, t.text) };
    column![round(icon, 52.0, bg, fg, Some(msg)), text(label).size(12).color(if on { t.primary } else { t.muted_strong })]
        .spacing(6)
        .align_x(Alignment::Center)
        .width(Length::Fill)
        .into()
}

/// An icon-only button with no frame (header icons).
fn icon_btn<'a>(state: &MainState, icon: &'static [u8], msg: Message) -> Element<'a, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let (ink, hover) = (t.text, t.soft);
    button(container(glyph(icon, 17.0, ink)).center_x(Length::Fill).center_y(Length::Fill))
        .width(30)
        .height(30)
        .padding(0)
        .on_press(msg)
        .style(move |_, status| button::Style {
            background: matches!(status, button::Status::Hovered | button::Status::Pressed).then(|| hover.into()),
            border: Border { radius: 10.0.into(), ..Default::default() },
            ..Default::default()
        })
        .into()
}

fn badge<'a>(label: &'static str, kind: ChipKind, dark: bool) -> Element<'a, Message> {
    let (bg, fg) = tint(dark, kind);
    container(text(label).size(10).font(bold()).color(fg))
        .padding([2, 7])
        .style(move |_| container::Style { background: Some(bg.into()), border: Border::default().rounded(8), ..Default::default() })
        .into()
}

/// "✓ Noise" style chip on the incoming screen.
fn on_chip<'a>(label: String, dark: bool) -> Element<'a, Message> {
    let (bg, fg) = tint(dark, ChipKind::Ok);
    container(row![glyph(icons::CHECK, 11.0, fg), text(label).size(11).font(bold()).color(fg)].spacing(4).align_y(Alignment::Center))
        .padding([4, 9])
        .style(move |_| container::Style { background: Some(bg.into()), border: Border::default().rounded(12), ..Default::default() })
        .into()
}

fn presence_color(dark: bool, p: Presence) -> Option<Color> {
    let t = style::tokens_for(dark);
    match p {
        Presence::Unknown => None,
        Presence::Available => Some(t.success),
        Presence::Ringing => Some(t.warning),
        Presence::OnCall => Some(t.danger),
    }
}

fn presence_word(p: Presence) -> &'static str {
    match p {
        Presence::Unknown => "",
        Presence::Available => "Available",
        Presence::Ringing => "Ringing",
        Presence::OnCall => "On a call",
    }
}

/// 01:23 or 1:02:03.
pub fn clock(s: u32) -> String {
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

/// "4m 12s", "25 s".
fn talk_time(s: u32) -> String {
    if s >= 60 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{s} s")
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// "10:02" for today, "Yesterday", or "3 d ago".
fn time_of(at: u64, midnight: u64) -> String {
    if at >= midnight {
        let s = at - midnight;
        format!("{:02}:{:02}", s / 3600, s / 60 % 60)
    } else if at + 86_400 >= midnight {
        "Yesterday".into()
    } else {
        format!("{} d ago", (midnight - at) / 86_400 + 1)
    }
}

fn who(l: &LineSnap) -> String {
    if l.remote_name.is_empty() {
        l.remote.clone()
    } else {
        l.remote_name.clone()
    }
}

/// The name of a number from the contacts, if it is one.
fn contact_name(state: &MainState, number: &str) -> Option<String> {
    state.settings.phone_contacts.iter().find(|c| c.number == number).map(|c| c.name.clone())
}

// ---------------------------------------------------------------------------------------------------------------
// Every tick
// ---------------------------------------------------------------------------------------------------------------

/// After `phone::tick`: find the ended call's recording (it is written a moment after the call ends).
pub fn tick(state: &mut MainState) {
    let p = &mut state.phone;
    let Some((rec, at)) = &p.ended else { return };
    if p.ended_recording.is_some() || p.ended_looked >= 12 || rec.secs == 0 || p.ended_looked % 2 == 1 && at.elapsed().as_millis() < 300 {
        p.ended_looked += 1;
        return;
    }
    p.ended_looked += 1;
    let since = std::time::SystemTime::now() - std::time::Duration::from_secs(rec.secs as u64 + 30);
    let dir = crate::setup::app_data_dir().join("transcripts");
    p.ended_recording = crate::transcript_files::recent_recordings(&dir, 3).into_iter().find(|r| r.modified >= since).map(|r| r.path);
}

/// The chip in the phone card's header.
fn phone_chip(state: &MainState) -> (&'static str, ChipKind) {
    let p = &state.phone;
    let s = &p.snap;
    if s.ringing_line().is_some() {
        ("Ringing", ChipKind::Off)
    } else if s.talking() {
        if s.all_held() {
            ("On hold", ChipKind::Warn)
        } else {
            ("On a call", ChipKind::Off)
        }
    } else if s.any_call() {
        ("Calling", ChipKind::Off)
    } else if p.ended.is_some() {
        ("Call ended", ChipKind::Warn)
    } else {
        match s.reg {
            RegState::On => ("Ready", ChipKind::Ok),
            RegState::SigningIn => ("Connecting", ChipKind::Warn),
            RegState::Off | RegState::Failed => ("Offline", ChipKind::Bad),
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The card (and the panel beside it)
// ---------------------------------------------------------------------------------------------------------------

pub fn view(state: &MainState) -> Element<'_, Message> {
    if state.phone.popup {
        return popup(state);
    }
    let card = card(state);
    let body: Element<'_, Message> = if state.settings.phone_panel {
        row![container(card).width(Length::Fixed(CARD_WIDTH)), panel(state)].spacing(8).into()
    } else {
        row![container(card).width(Length::Fill), collapse_tab(state, false)].into()
    };
    mouse_area(container(body).padding(4)).on_press(Message::DragWindow).into()
}

/// The thin tab at the card's right edge that opens (or closes) the panel.
fn collapse_tab<'a>(state: &MainState, open: bool) -> Element<'a, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let (bg, line, ink) = (t.surface, t.line, t.muted);
    container(
        button(container(glyph(if open { icons::CHEVRON_RIGHT } else { icons::CHEVRON_LEFT }, 14.0, ink)).center_y(Length::Fill))
            .width(14)
            .height(64)
            .padding(0)
            .on_press(m(PhoneMsg::TogglePanel))
            .style(move |_, _| button::Style {
                background: Some(bg.into()),
                border: Border { color: line, width: 1.0, radius: 6.0.into() },
                ..Default::default()
            }),
    )
    .center_y(Length::Fill)
    .into()
}

fn frame<'a>(state: &MainState, content: Element<'a, Message>) -> Element<'a, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let (bg, line) = (t.page, t.line);
    container(content).padding(14).width(Length::Fill).height(Length::Fill).style(move |_| container::Style {
        background: Some(bg.into()),
        border: Border { color: line, width: 1.0, radius: 16.0.into() },
        ..Default::default()
    })
    .into()
}

fn card(state: &MainState) -> Element<'_, Message> {
    let p = &state.phone;
    let dark = state.settings.theme_dark;
    let base: Element<'_, Message> = match p.page {
        Page::Settings => settings_page(state),
        Page::Admin => admin_page(state),
        Page::Phone => {
            let (label, kind) = phone_chip(state);
            let header = row![
                tabs::logo_with_wordmark(dark, 22.0),
                tabs::chip(label, kind, dark),
                space().width(Length::Fill),
                icon_btn(state, icons::WAVE, m(PhoneMsg::ToggleView)),
                icon_btn(state, icons::GEAR, m(PhoneMsg::ShowPage(Page::Settings))),
                icon_btn(state, icons::CLOSE, Message::WindowClosed),
            ]
            .spacing(6)
            .align_y(Alignment::Center);
            column![header, tiles(state), accent_line(state), screen(state)].spacing(10).into()
        }
    };
    let base = frame(state, base);
    // A sheet over the card: the password (admin), or the phone's own.
    let sheet: Option<Element<'_, Message>> = if let (Some(pw), true) = (&state.password, p.admin_pending) {
        Some(password_sheet(state, pw))
    } else if p.page == Page::Phone {
        match p.sheet {
            Sheet::None => None,
            Sheet::Accent => Some(accent_sheet(state)),
            Sheet::Transfer => Some(transfer_sheet(state)),
            Sheet::Keypad => Some(keypad_sheet(state)),
            Sheet::More => Some(more_sheet(state)),
        }
    } else {
        None
    };
    match sheet {
        Some(s) => over(state, base, s),
        None => base,
    }
}

/// `sheet` slid up from the bottom over `base`, which is dimmed; a click on the dimmed part closes it.
fn over<'a>(state: &MainState, base: Element<'a, Message>, sheet: Element<'a, Message>) -> Element<'a, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let (surface, line) = (t.surface, t.line);
    let close = if state.phone.admin_pending { Message::CancelPassword } else { m(PhoneMsg::CloseSheet) };
    let dim = mouse_area(
        container(space()).width(Length::Fill).height(Length::Fill).style(|_| container::Style {
            background: Some(Color { r: 0.05, g: 0.08, b: 0.15, a: 0.45 }.into()),
            border: Border { radius: 16.0.into(), ..Default::default() },
            ..Default::default()
        }),
    )
    .on_press(close);
    let handle = container(space().width(36).height(4)).style(move |_| container::Style {
        background: Some(line.into()),
        border: Border { radius: 2.0.into(), ..Default::default() },
        ..Default::default()
    });
    let sheet = container(column![container(handle).center_x(Length::Fill), sheet].spacing(12)).padding(18).width(Length::Fill).style(move |_| {
        container::Style {
            background: Some(surface.into()),
            border: Border { color: line, width: 1.0, radius: iced::border::Radius { top_left: 18.0, top_right: 18.0, bottom_right: 16.0, bottom_left: 16.0 } },
            ..Default::default()
        }
    });
    stack![base, dim, opaque(container(sheet).height(Length::Fill).align_y(iced::alignment::Vertical::Bottom))].into()
}

/// Noise / Accent / Record / Transcript.
fn tiles(state: &MainState) -> Element<'_, Message> {
    let h = &state.handles;
    let allowed = tabs::allowed(state);
    let rules = h.server().rules;
    let cancel_on = h.mic_noise.is_on() || h.mic_bvc.is_on() || h.echo_cancel.is_on();
    let record_on = locked_or(rules.record, state.settings.record_calls);
    let transcript_on = locked_or(rules.transcript, state.settings.transcript_on);
    let accent_on = allowed.accent && state.settings.phone_accent_on_calls;
    let tile = |icon: &'static [u8], label: &'static str, on: bool, msg: Option<Message>| -> Element<'static, Message> {
        let t = style::tokens_for(state.settings.theme_dark);
        let ink = if on { t.primary } else { t.muted_strong };
        btn(column![glyph(icon, 18.0, ink), text(label).size(12).font(bold())].spacing(4).align_x(Alignment::Center).width(Length::Fill))
            .width(Length::Fill)
            .padding([8, 2])
            .on_press_maybe(msg)
            .style(style::tile(on))
            .into()
    };
    row![
        tile(icons::WAVE, "Noise", cancel_on, (allowed.nc || allowed.bvc).then_some(Message::ToggleCancelNoise(!cancel_on))),
        tile(icons::TRANSLATE, "Accent", accent_on, allowed.accent.then_some(m(PhoneMsg::ToggleAccentOnCalls(!accent_on)))),
        tile(icons::RECORD, "Record", record_on, (rules.record == Mode::Agent).then_some(Message::ToggleRecordCalls(!record_on))),
        tile(icons::CAPTIONS, "Transcript", transcript_on, (rules.transcript == Mode::Agent).then_some(Message::ToggleTranscript(!transcript_on))),
    ]
    .spacing(8)
    .into()
}

fn accent_line(state: &MainState) -> Element<'_, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let value = if !tabs::allowed(state).accent {
        "Not in your license"
    } else if !state.settings.phone_accent_on_calls {
        "Off"
    } else if state.handles.accent.voice() > 0 {
        "On \u{00B7} converting"
    } else {
        "On for calls"
    };
    row![
        text("Accent voice").size(12).color(t.muted),
        text(value).size(12).font(bold()).color(t.text).width(Length::Fill),
        btn(text("Change").size(12).font(bold()).color(t.primary)).padding([2, 4]).on_press(m(PhoneMsg::OpenSheet(Sheet::Accent))).style(style::text_button),
    ]
    .spacing(6)
    .align_y(Alignment::Center)
    .into()
}

/// Which screen the card shows under the tiles.
fn screen(state: &MainState) -> Element<'_, Message> {
    let p = &state.phone;
    if let Some(i) = p.snap.ringing_line() {
        return incoming(state, i);
    }
    let active = p.line(p.active);
    if active.state != LineState::Idle {
        return in_call(state, p.active);
    }
    if let Some(i) = p.snap.lines.iter().position(|l| l.state != LineState::Idle) {
        return in_call(state, i);
    }
    if let Some((rec, at)) = &p.ended {
        return ended(state, rec, *at);
    }
    dial_pad(state)
}

/// A white card filling the rest of the phone card.
fn panel_box<'a>(content: Element<'a, Message>) -> Element<'a, Message> {
    container(content).padding(16).width(Length::Fill).height(Length::Fill).style(style::card).into()
}

// ----------------------------------------------------------------------------------------------- dial pad

const KEYS: [(char, &str); 12] = [
    ('1', ""),
    ('2', "ABC"),
    ('3', "DEF"),
    ('4', "GHI"),
    ('5', "JKL"),
    ('6', "MNO"),
    ('7', "PQRS"),
    ('8', "TUV"),
    ('9', "WXYZ"),
    ('*', ""),
    ('0', "+"),
    ('#', ""),
];

fn key_grid<'a>(state: &MainState, size: f32) -> Element<'a, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let (bg, ink, muted) = (t.soft, t.text, t.muted);
    let line = t.line;
    let mut pad = column![].spacing(10).align_x(Alignment::Center);
    for chunk in KEYS.chunks(3) {
        let mut r = row![].spacing(26);
        for &(c, letters) in chunk {
            let mut face = column![text(c.to_string()).size(size * 0.4).color(ink)].align_x(Alignment::Center);
            if !letters.is_empty() {
                face = face.push(text(letters).size(9).font(bold()).color(muted));
            }
            r = r.push(
                button(container(face).center_x(Length::Fill).center_y(Length::Fill))
                    .width(size)
                    .height(size)
                    .padding(0)
                    .on_press(m(PhoneMsg::Key(c)))
                    .style(move |_, status| button::Style {
                        background: Some(if matches!(status, button::Status::Hovered | button::Status::Pressed) { line } else { bg }.into()),
                        border: Border { radius: (size / 2.0).into(), ..Default::default() },
                        ..Default::default()
                    }),
            );
        }
        pad = pad.push(r);
    }
    pad.into()
}

fn dial_pad(state: &MainState) -> Element<'_, Message> {
    let p = &state.phone;
    let t = style::tokens_for(state.settings.theme_dark);
    let dark = state.settings.theme_dark;
    let mut col = column![].spacing(12).align_x(Alignment::Center);

    if p.snap.reg != RegState::On {
        col = col.push(offline_banner(state));
    }
    let number = text_input("Enter number", &p.dial)
        .on_input(|s| m(PhoneMsg::DialInput(s)))
        .on_submit(m(PhoneMsg::CallOrAnswer))
        .size(26)
        .padding([6, 8])
        .align_x(iced::alignment::Horizontal::Center)
        .style(style::bare_input);
    col = col.push(number);
    if let Some((note, _)) = &p.note {
        col = col.push(text(note.clone()).size(12).color(t.warning));
    }
    col = col.push(key_grid(state, 62.0));

    let can_call = p.snap.reg == RegState::On;
    let green = if can_call { GREEN } else { Color { a: 0.45, ..GREEN } };
    let back: Element<'_, Message> = if p.dial.is_empty() {
        space().width(48).into()
    } else {
        round(icons::CHEVRON_LEFT, 48.0, t.soft, t.muted_strong, Some(m(PhoneMsg::Backspace)))
    };
    let theme_btn = round(if dark { icons::SUN } else { icons::MOON }, 48.0, t.surface, t.muted_strong, Some(m(PhoneMsg::ToggleDark)));
    col = col.push(
        row![back, round(icons::PHONE, 64.0, green, Color::WHITE, Some(m(PhoneMsg::CallOrAnswer))), theme_btn]
            .spacing(30)
            .align_y(Alignment::Center),
    );
    scrollable(col.width(Length::Fill)).height(Length::Fill).into()
}

fn offline_banner(state: &MainState) -> Element<'_, Message> {
    let p = &state.phone;
    let dark = state.settings.theme_dark;
    let (bg, fg) = tint(dark, if p.snap.reg == RegState::SigningIn { ChipKind::Warn } else { ChipKind::Bad });
    let set_up = !state.settings.phone_account.user.trim().is_empty();
    let (title, detail) = match p.snap.reg {
        RegState::SigningIn => ("Connecting to the phone system".to_string(), "Calls can start in a moment.".to_string()),
        _ if !set_up => ("Phone not set up".to_string(), "Ask your admin to add your extension (Settings, Admin settings).".to_string()),
        _ => (
            "You're offline".to_string(),
            if p.snap.reg_text.is_empty() { "Not connected to the phone system.".to_string() } else { p.snap.reg_text.clone() },
        ),
    };
    let mut r = row![column![text(title).size(13).font(bold()).color(fg), text(detail).size(12).color(fg)].spacing(2).width(Length::Fill)]
        .spacing(10)
        .align_y(Alignment::Center);
    if set_up && p.snap.reg != RegState::SigningIn {
        r = r.push(btn(text("Retry").size(12).font(bold())).padding([6, 14]).on_press(m(PhoneMsg::Retry)).style(style::outline));
    }
    container(r).padding([10, 12]).width(Length::Fill).style(move |_| container::Style {
        background: Some(bg.into()),
        border: Border { radius: 10.0.into(), ..Default::default() },
        ..Default::default()
    })
    .into()
}

// ----------------------------------------------------------------------------------------------- incoming

fn avatar<'a>(state: &MainState, size: f32) -> Element<'a, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let (soft, ring, ink) = (t.primary_soft, Color { a: 0.35, ..t.primary_soft }, t.primary);
    let inner = container(glyph(icons::USER, size * 0.35, ink))
        .width(size)
        .height(size)
        .center_x(Length::Fixed(size))
        .center_y(Length::Fixed(size))
        .style(move |_| container::Style { background: Some(soft.into()), border: Border::default().rounded(size / 2.0), ..Default::default() });
    let outer = size * 1.35;
    container(inner)
        .width(outer)
        .height(outer)
        .center_x(Length::Fixed(outer))
        .center_y(Length::Fixed(outer))
        .style(move |_| container::Style { background: Some(ring.into()), border: Border::default().rounded(outer / 2.0), ..Default::default() })
        .into()
}

/// What will be on for this call: "Noise", "Accent", "Recording", "Transcript".
fn on_for_call(state: &MainState) -> Vec<&'static str> {
    let h = &state.handles;
    let rules = h.server().rules;
    let allowed = tabs::allowed(state);
    let mut v = Vec::new();
    if h.mic_noise.is_on() || h.mic_bvc.is_on() {
        v.push("Noise");
    }
    if allowed.accent && (state.settings.phone_accent_on_calls || state.settings.accent_on) {
        v.push("Accent");
    }
    if locked_or(rules.record, state.settings.record_calls) {
        v.push("Recording");
    }
    if locked_or(rules.transcript, state.settings.transcript_on) {
        v.push("Transcript");
    }
    v
}

fn incoming(state: &MainState, i: usize) -> Element<'_, Message> {
    let p = &state.phone;
    let t = style::tokens_for(state.settings.theme_dark);
    let dark = state.settings.theme_dark;
    let l = p.line(i);
    let name = contact_name(state, &l.remote).or_else(|| (!l.remote_name.is_empty()).then(|| l.remote_name.clone()));
    let title = name.clone().unwrap_or_else(|| l.remote.clone());
    let sub = match name {
        Some(_) => format!("{} \u{00B7} Line {}", l.remote, i + 1),
        None => format!("Line {}", i + 1),
    };
    let chips: Vec<Element<'_, Message>> = on_for_call(state).into_iter().map(|c| on_chip(c.to_string(), dark)).collect();
    let mut chip_rows = column![].spacing(6).align_x(Alignment::Center);
    let mut it = chips.into_iter();
    loop {
        let a: Vec<_> = it.by_ref().take(3).collect();
        if a.is_empty() {
            break;
        }
        chip_rows = chip_rows.push(row(a).spacing(6));
    }
    let mut col = column![
        text("INCOMING CALL").size(12).font(bold()).color(t.primary),
        avatar(state, 72.0),
        text(title).size(24).font(bold()).color(t.text),
        text(sub).size(13).color(t.muted),
        chip_rows,
    ]
    .spacing(10)
    .align_x(Alignment::Center);
    if p.snap.talking() {
        col = col.push(text("Answering puts your current call on hold.").size(12).color(t.warning));
    }
    let answer = column![round(icons::PHONE, 64.0, GREEN, Color::WHITE, Some(m(PhoneMsg::Answer(i)))), text("Answer").size(13).color(t.muted_strong)]
        .spacing(6)
        .align_x(Alignment::Center);
    let decline = column![round(icons::HANG_UP, 64.0, RED, Color::WHITE, Some(m(PhoneMsg::Decline(i)))), text("Decline").size(13).color(t.muted_strong)]
        .spacing(6)
        .align_x(Alignment::Center);
    panel_box(
        column![col, space().height(Length::Fill), row![decline, space().width(Length::Fill), answer].padding([0, 24])]
            .width(Length::Fill)
            .align_x(Alignment::Center)
            .into(),
    )
}

// ----------------------------------------------------------------------------------------------- in call

fn waveform<'a>(state: &MainState) -> Element<'a, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let ink = t.primary;
    let mut r = row![].spacing(3).align_y(Alignment::Center).height(36);
    let n = state.phone.levels.len();
    for k in 0..23usize {
        let lvl = if k + n >= 23 { state.phone.levels[k + n - 23] } else { 0.0 };
        // A gentle shape so silence still shows a line, and speech lifts the middle most.
        let shape = 1.0 - ((k as f32 - 11.0) / 12.0).abs() * 0.6;
        let h = (3.0 + lvl.clamp(0.0, 1.0).sqrt() * 32.0 * shape).min(34.0);
        r = r.push(container(space()).width(3).height(h).style(move |_| container::Style {
            background: Some(ink.into()),
            border: Border { radius: 1.5.into(), ..Default::default() },
            ..Default::default()
        }));
    }
    r.into()
}

/// The last thing the caller and the agent said.
fn live_lines(state: &MainState) -> Element<'_, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let on = locked_or(state.handles.server().rules.transcript, state.settings.transcript_on);
    let mut col = column![row![text("\u{25CF}").size(9).color(if on { t.danger } else { t.muted }), text("Live transcript").size(12).font(bold())]
        .spacing(6)
        .align_y(Alignment::Center)]
    .spacing(4);
    if !on {
        col = col.push(text("Off. Turn on Transcript above to see the call as text.").size(12).color(t.muted));
    } else {
        let (lines, _) = state.handles.transcript.snapshot(30);
        let last = |side: asr_onnx::pipeline::Side| lines.iter().rev().find(|l| l.side == side).map(|l| l.text.clone());
        let caller = last(asr_onnx::pipeline::Side::Caller).unwrap_or_else(|| "\u{2026}".into());
        let you = last(asr_onnx::pipeline::Side::Agent).unwrap_or_else(|| "\u{2026}".into());
        col = col
            .push(row![text("Caller").size(12).font(bold()), text(caller).size(12).color(t.muted_strong)].spacing(6))
            .push(row![text("You").size(12).font(bold()).color(t.primary), text(you).size(12).color(t.muted_strong)].spacing(6));
    }
    container(col).padding(10).width(Length::Fill).style(style::soft_box).into()
}

fn in_call(state: &MainState, i: usize) -> Element<'_, Message> {
    let p = &state.phone;
    let t = style::tokens_for(state.settings.theme_dark);
    let l = p.line(i);
    let consult = consult_line(&p.snap);
    let title = contact_name(state, &l.remote).unwrap_or_else(|| who(&l));
    let timer = clock(l.connected_secs);
    let (status, color) = match l.state {
        LineState::Calling if l.ringing => ("Ringing\u{2026}".to_string(), t.primary),
        LineState::Calling => ("Calling\u{2026}".to_string(), t.primary),
        LineState::Held => (format!("On hold \u{00B7} {timer}"), t.warning),
        LineState::Connected if l.transferring => ("Transferring\u{2026}".to_string(), t.primary),
        LineState::Connected if l.remote_hold => (format!("Held by the caller \u{00B7} {timer}"), t.warning),
        LineState::Connected if l.conf => (format!("Conference \u{00B7} {timer}"), t.success),
        _ => (format!("Connected \u{00B7} {timer}"), t.success),
    };
    let mut col = column![
        text(title).size(24).font(bold()).color(t.text),
        row![text("\u{25CF}").size(9).color(color), text(status).size(13).font(bold()).color(color)].spacing(6).align_y(Alignment::Center),
    ]
    .spacing(8)
    .align_x(Alignment::Center);
    if !l.codec.is_empty() && l.state == LineState::Connected {
        col = col.push(text(format!("Line {} \u{00B7} {}", i + 1, l.codec)).size(11).color(t.muted));
    }
    col = col.push(waveform(state)).push(live_lines(state));

    // Attended transfer in progress: finish or go back to the caller.
    if let Some(c) = consult {
        let colleague = p.line(c);
        let held = colleague.consult_of.map(|o| who(&p.line(o))).unwrap_or_default();
        let (bg, fg) = tint(state.settings.theme_dark, ChipKind::Off);
        col = col.push(
            container(
                column![
                    text(format!("Talking to {} \u{00B7} {} on hold", contact_name(state, &colleague.remote).unwrap_or_else(|| who(&colleague)), held))
                        .size(12)
                        .font(bold())
                        .color(fg),
                    row![
                        btn(container(text("Cancel").size(13)).center_x(Length::Fill)).width(Length::Fill).padding([8, 0]).on_press(m(PhoneMsg::CancelConsult)).style(style::outline),
                        btn(container(text("Complete transfer").size(13).font(bold())).center_x(Length::Fill))
                            .width(Length::Fill)
                            .padding([8, 0])
                            .on_press_maybe((colleague.state == LineState::Connected).then(|| m(PhoneMsg::CompleteTransfer)))
                            .style(style::primary),
                    ]
                    .spacing(8),
                ]
                .spacing(8),
            )
            .padding(10)
            .width(Length::Fill)
            .style(move |_| container::Style { background: Some(bg.into()), border: Border::default().rounded(10), ..Default::default() }),
        );
    }
    if let Some((note, _)) = &p.note {
        col = col.push(text(note.clone()).size(12).color(t.warning));
    }

    let talking = matches!(l.state, LineState::Connected | LineState::Held);
    let controls: Element<'_, Message> = if talking {
        row![
            control(state, if p.snap.muted { icons::MIC_OFF } else { icons::MIC }, if p.snap.muted { "Unmute" } else { "Mute" }, p.snap.muted, m(PhoneMsg::Mute)),
            control(state, icons::PAUSE, if l.state == LineState::Held { "Resume" } else { "Hold" }, l.state == LineState::Held, m(PhoneMsg::Hold)),
            control(state, icons::KEYPAD, "Keypad", p.sheet == Sheet::Keypad, m(PhoneMsg::OpenSheet(Sheet::Keypad))),
            control(state, icons::TRANSFER, "Transfer", p.sheet == Sheet::Transfer, m(PhoneMsg::OpenSheet(Sheet::Transfer))),
            control(state, icons::MORE, "More", p.sheet == Sheet::More, m(PhoneMsg::OpenSheet(Sheet::More))),
        ]
        .spacing(2)
        .into()
    } else {
        space().height(1).into()
    };
    panel_box(
        column![
            scrollable(col.width(Length::Fill)).height(Length::Fill),
            controls,
            container(round(icons::HANG_UP, 62.0, RED, Color::WHITE, Some(m(PhoneMsg::Hangup)))).center_x(Length::Fill),
        ]
        .spacing(14)
        .into(),
    )
}

// ----------------------------------------------------------------------------------------------- call ended

/// (title, colour kind) for a finished call.
fn ended_title(rec: &CallRecord) -> (String, ChipKind) {
    match rec.direction {
        Direction::Missed => ("Missed call".into(), ChipKind::Bad),
        Direction::Declined => ("Call declined".into(), ChipKind::Warn),
        Direction::Outgoing if rec.secs == 0 => {
            let n = rec.note.split(" \u{00B7} ").next().unwrap_or("").trim();
            (if n.is_empty() || n == "Cancelled" { "Call cancelled".into() } else { n.to_string() }, ChipKind::Warn)
        }
        Direction::Incoming if rec.they_ended => ("Caller hung up".into(), ChipKind::Warn),
        Direction::Outgoing if rec.they_ended => ("They hung up".into(), ChipKind::Warn),
        _ if rec.note.starts_with("Transferred") => (rec.note.split(" \u{00B7} ").next().unwrap_or("Transferred").to_string(), ChipKind::Off),
        _ => ("Call ended".into(), ChipKind::Warn),
    }
}

fn ended<'a>(state: &'a MainState, rec: &'a CallRecord, at: Instant) -> Element<'a, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let dark = state.settings.theme_dark;
    let (title, kind) = ended_title(rec);
    let (bg, fg) = tint(dark, kind);
    let icon = container(glyph(icons::HANG_UP, 28.0, fg)).width(64).height(64).center_x(Length::Fixed(64.0)).center_y(Length::Fixed(64.0)).style(move |_| {
        container::Style { background: Some(bg.into()), border: Border::default().rounded(32), ..Default::default() }
    });
    let name = contact_name(state, &rec.number).unwrap_or_else(|| if rec.name.is_empty() { rec.number.clone() } else { rec.name.clone() });
    let sub = if rec.secs > 0 { format!("{name} \u{00B7} {}", clock(rec.secs)) } else { name };
    let mut col = column![icon, text(title).size(22).font(bold()).color(t.text), text(sub).size(13).color(t.muted)].spacing(8).align_x(Alignment::Center);

    let mut files = column![].spacing(0);
    let file_row = |label: &'static str, action: &'static str, msg: Message| -> Element<'static, Message> {
        column![
            container(space()).width(Length::Fill).height(1).style(style::rule_line),
            row![
                glyph(icons::CHECK, 14.0, t.success),
                text(label).size(13).color(t.text).width(Length::Fill),
                btn(text(action).size(13).font(bold()).color(t.primary)).padding([2, 4]).on_press(msg).style(style::text_button),
            ]
            .spacing(8)
            .padding([12, 0])
            .align_y(Alignment::Center),
        ]
        .into()
    };
    if let Some(path) = &state.phone.ended_recording {
        files = files.push(file_row("Recording saved", "Play", Message::PlayRecording(path.clone())));
        let transcript = path.with_extension("txt");
        let jsonl = path.with_extension("jsonl");
        if transcript.exists() || jsonl.exists() {
            files = files.push(file_row("Transcript saved", "Open", Message::ShowRecording(if transcript.exists() { transcript } else { jsonl })));
        }
        files = files.push(container(space()).width(Length::Fill).height(1).style(style::rule_line));
    }
    col = col.push(files);

    let left = ENDED_FOR.as_secs().saturating_sub(at.elapsed().as_secs()).max(1);
    let call_back = btn(container(text("Call back").size(14).font(bold())).center_x(Length::Fill))
        .width(Length::Fill)
        .padding([12, 0])
        .on_press(m(PhoneMsg::CallNumber(rec.number.clone())))
        .style(style::outline);
    let next = btn(container(text("Next call").size(14).font(bold()).color(Color::WHITE)).center_x(Length::Fill))
        .width(Length::Fill)
        .padding([12, 0])
        .on_press(m(PhoneMsg::NextCall))
        .style(style::primary);
    panel_box(
        column![
            col,
            space().height(Length::Fill),
            row![call_back, next].spacing(10),
            container(text(format!("Back to the dial pad in {left} s")).size(12).color(t.muted)).center_x(Length::Fill),
        ]
        .spacing(10)
        .into(),
    )
}

// ----------------------------------------------------------------------------------------------- sheets

fn sheet_title<'a>(title: &'static str) -> Element<'a, Message> {
    text(title).size(17).font(bold()).into()
}

fn accent_sheet(state: &MainState) -> Element<'_, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let allowed = tabs::allowed(state).accent;
    let on = allowed && state.settings.phone_accent_on_calls;
    let desc = if allowed {
        "Indian \u{2192} American, keeps your own voice. Turns on when a call connects and off after it."
    } else {
        "Not included in your license."
    };
    column![
        sheet_title("Accent voice"),
        row![
            column![text("Convert my accent on calls").size(14), text(desc).size(12).color(t.muted)].spacing(3).width(Length::Fill),
            toggler(on).on_toggle_maybe(allowed.then_some(|v| m(PhoneMsg::ToggleAccentOnCalls(v)))).size(24).style(style::toggle),
        ]
        .spacing(12)
        .align_y(Alignment::Center),
        btn(container(text("Done").size(14).font(bold()).color(Color::WHITE)).center_x(Length::Fill))
            .width(Length::Fill)
            .padding([11, 0])
            .on_press(m(PhoneMsg::CloseSheet))
            .style(style::primary),
    ]
    .spacing(14)
    .into()
}

fn transfer_sheet(state: &MainState) -> Element<'_, Message> {
    let p = &state.phone;
    let t = style::tokens_for(state.settings.theme_dark);
    let dark = state.settings.theme_dark;
    // Quick picks: supervisors and queues first, at most four.
    let mut quick: Vec<&crate::settings::PhoneContact> = state.settings.phone_contacts.iter().filter(|c| c.group != "My team").collect();
    quick.extend(state.settings.phone_contacts.iter().filter(|c| c.group == "My team"));
    let mut chips = row![].spacing(6);
    for c in quick.into_iter().take(4) {
        let dot = presence_color(dark, p.snap.presence_of(&c.number));
        let mut face = row![].spacing(5).align_y(Alignment::Center);
        if let Some(d) = dot {
            face = face.push(text("\u{25CF}").size(8).color(d));
        }
        face = face.push(text(c.name.clone()).size(12).font(bold()));
        chips = chips.push(btn(face).padding([6, 12]).on_press(m(PhoneMsg::TransferTo(c.number.clone()))).style(style::tile(p.transfer_to == c.number)));
    }
    let ready = !p.transfer_to.trim().is_empty();
    column![
        sheet_title("Transfer call"),
        text("Extension or number").size(12).color(t.muted),
        text_input("e.g. 2045", &p.transfer_to)
            .on_input(|s| m(PhoneMsg::TransferTo(s)))
            .on_submit(m(PhoneMsg::TalkFirst))
            .padding([10, 12])
            .size(15),
        scrollable(chips).direction(scrollable::Direction::Horizontal(scrollable::Scrollbar::new().width(2).scroller_width(2))),
        row![
            btn(container(text("Talk first").size(14).font(bold())).center_x(Length::Fill))
                .width(Length::Fill)
                .padding([12, 0])
                .on_press_maybe(ready.then(|| m(PhoneMsg::TalkFirst)))
                .style(style::outline),
            btn(container(text("Transfer now").size(14).font(bold()).color(Color::WHITE)).center_x(Length::Fill))
                .width(Length::Fill)
                .padding([12, 0])
                .on_press_maybe(ready.then(|| m(PhoneMsg::TransferNow)))
                .style(style::primary),
        ]
        .spacing(10),
        text("Talk first: the caller waits on hold while you speak to them, then you complete the transfer.").size(11).color(t.muted),
        container(btn(text("Cancel").size(13).color(t.muted_strong)).padding([4, 10]).on_press(m(PhoneMsg::CloseSheet)).style(style::text_button)).center_x(Length::Fill),
    ]
    .spacing(10)
    .into()
}

fn keypad_sheet(state: &MainState) -> Element<'_, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    column![
        row![sheet_title("Keypad"), space().width(Length::Fill), text("Tones go to the caller").size(12).color(t.muted)].align_y(Alignment::Center),
        container(key_grid(state, 54.0)).center_x(Length::Fill),
        container(btn(text("Done").size(13).font(bold()).color(t.primary)).padding([4, 10]).on_press(m(PhoneMsg::CloseSheet)).style(style::text_button)).center_x(Length::Fill),
    ]
    .spacing(12)
    .into()
}

fn more_sheet(state: &MainState) -> Element<'_, Message> {
    let p = &state.phone;
    let t = style::tokens_for(state.settings.theme_dark);
    let active = p.line(p.active);
    let tile = |label: &'static str, sub: &'static str, on: bool, msg: PhoneMsg| -> Element<'static, Message> {
        btn(column![text(label).size(13).font(bold()), text(sub).size(10)].spacing(2).width(Length::Fill))
            .width(Length::Fill)
            .padding([8, 10])
            .on_press(m(msg))
            .style(style::tile(on))
            .into()
    };
    let mut lines = row![].spacing(6);
    for i in 0..sip_phone::LINES {
        let l = p.line(i);
        let dot = match l.state {
            LineState::Idle => t.line_strong,
            LineState::Calling => t.primary,
            LineState::Ringing | LineState::Held => t.warning,
            LineState::Connected => t.success,
        };
        lines = lines.push(
            btn(column![text(format!("{}", i + 1)).size(13).font(bold()), text("\u{25CF}").size(8).color(dot)].spacing(0).align_x(Alignment::Center).width(Length::Fill))
                .width(Length::Fill)
                .padding([5, 0])
                .on_press(m(PhoneMsg::SelectLine(i)))
                .style(style::tile(i == p.active)),
        );
    }
    column![
        sheet_title("More"),
        row![
            tile("Conference", "Join the calls", active.conf, PhoneMsg::Conference),
            tile("Record line", "Phone's own file", active.recording, PhoneMsg::Record),
        ]
        .spacing(8),
        row![tile("Flash", "Hook flash to PBX", false, PhoneMsg::Flash), tile("Redial", "Last number", false, PhoneMsg::Redial)].spacing(8),
        row![
            tile("Do not disturb", "Decline new calls", p.snap.dnd, PhoneMsg::ToggleDnd),
            tile("Auto answer", "Pick up by itself", p.snap.auto_answer, PhoneMsg::ToggleAutoAnswer),
        ]
        .spacing(8),
        text("Lines").size(12).color(t.muted),
        lines,
        container(btn(text("Done").size(13).font(bold()).color(t.primary)).padding([4, 10]).on_press(m(PhoneMsg::CloseSheet)).style(style::text_button)).center_x(Length::Fill),
    ]
    .spacing(10)
    .into()
}

/// Admin settings password: three wrong tries, then a one-minute wait.
fn password_sheet<'a>(state: &MainState, pw: &super::PasswordPrompt) -> Element<'a, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let (soft, ink) = (t.primary_soft, t.primary);
    let lock = container(glyph(icons::LOCK, 22.0, ink)).width(52).height(52).center_x(Length::Fixed(52.0)).center_y(Length::Fixed(52.0)).style(move |_| {
        container::Style { background: Some(soft.into()), border: Border::default().rounded(26), ..Default::default() }
    });
    let waiting = super::password_wait_left(state);
    let mut col = column![
        container(lock).center_x(Length::Fill),
        container(text("Admin settings are protected").size(17).font(bold())).center_x(Length::Fill),
        container(text("Ask your team lead or IT admin to enter the password.").size(12).color(t.muted)).center_x(Length::Fill),
        text("Admin password").size(12).color(t.muted_strong),
        text_input("Password", &pw.input)
            .id(super::PASSWORD_FIELD_ID)
            .secure(true)
            .on_input_maybe(waiting.is_none().then_some(Message::PasswordInput))
            .on_submit(Message::SubmitPassword)
            .padding([10, 12])
            .size(14),
    ]
    .spacing(8);
    if let Some(line) = super::password_error_line(state, pw) {
        col = col.push(text(line).size(12).color(t.danger));
    }
    col.push(
        btn(container(text("Unlock").size(14).font(bold()).color(Color::WHITE)).center_x(Length::Fill))
            .width(Length::Fill)
            .padding([12, 0])
            .on_press_maybe(waiting.is_none().then_some(Message::SubmitPassword))
            .style(style::primary),
    )
    .push(container(btn(text("Cancel").size(13).color(t.muted_strong)).padding([4, 10]).on_press(Message::CancelPassword).style(style::text_button)).center_x(Length::Fill))
    .into()
}

// ----------------------------------------------------------------------------------------------- pages

fn page_head<'a>(state: &MainState, title: &'static str, back: Message, trailing: Option<Element<'a, Message>>) -> Element<'a, Message> {
    let mut r = row![icon_btn(state, icons::CHEVRON_LEFT, back), text(title).size(18).font(bold()), space().width(Length::Fill)].spacing(8).align_y(Alignment::Center);
    if let Some(tr) = trailing {
        r = r.push(tr);
    }
    r.push(icon_btn(state, icons::CLOSE, Message::WindowClosed)).into()
}

fn section<'a>(content: Element<'a, Message>) -> Element<'a, Message> {
    container(content).padding(14).width(Length::Fill).style(style::card).into()
}

fn section_title<'a>(state: &MainState, icon: &'static [u8], title: &'static str) -> Element<'a, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    row![glyph(icon, 16.0, t.muted_strong), text(title).size(15).font(bold())].spacing(8).align_y(Alignment::Center).into()
}

fn settings_page(state: &MainState) -> Element<'_, Message> {
    let p = &state.phone;
    let t = style::tokens_for(state.settings.theme_dark);
    let testing = p.mic_test_until.is_some();
    let level = if p.snap.talking() { p.snap.mic_level } else { state.input_level };
    let mic = section(
        column![
            section_title(state, icons::MIC, "Microphone"),
            tabs::mic_select(state),
            row![
                text("Level").size(12).color(t.muted).width(Length::Fixed(52.0)),
                progress_bar(0.0..=1.0, level.clamp(0.0, 1.0)).girth(Length::Fixed(6.0)).style(style::meter),
                btn(text("Test mic").size(12).font(bold())).padding([6, 12]).on_press(m(PhoneMsg::TestMic)).style(style::outline),
            ]
            .spacing(10)
            .align_y(Alignment::Center),
        ]
        .push(text(if testing { "Say a few words: the bar should move with your voice." } else { "" }).size(12).color(t.primary))
        .spacing(10)
        .into(),
    );
    let speaker = section(
        column![
            section_title(state, icons::HEADPHONES, "Speaker / headset"),
            tabs::device_select(
                crate::device_rules::only_virtual(&state.devices.render, false),
                &state.settings.real_speaker_output_device_id,
                state.devices.default_render.as_deref(),
                "Default speakers",
                Message::SelectRealSpeakerOutput,
            ),
            row![
                text("Volume").size(12).color(t.muted).width(Length::Fixed(52.0)),
                slider(0.0..=200.0, p.speaker_volume, |v| m(PhoneMsg::SpeakerVolume(v))).step(5.0_f32),
                btn(text("Play test").size(12).font(bold())).padding([6, 12]).on_press(m(PhoneMsg::PlayTest)).style(style::outline),
            ]
            .spacing(10)
            .align_y(Alignment::Center),
        ]
        .spacing(10)
        .into(),
    );
    let calls = section(
        column![
            section_title(state, icons::BELL, "Incoming calls"),
            row![
                text("Show pop-up when a call comes in").size(13).width(Length::Fill),
                toggler(state.settings.phone_popup).on_toggle(|v| m(PhoneMsg::TogglePopup(v))).size(22).style(style::toggle),
            ]
            .align_y(Alignment::Center),
        ]
        .spacing(10)
        .into(),
    );
    let (soft, ink) = (t.soft, t.muted_strong);
    let lock = container(glyph(icons::LOCK, 17.0, ink)).width(36).height(36).center_x(Length::Fixed(36.0)).center_y(Length::Fixed(36.0)).style(move |_| {
        container::Style { background: Some(soft.into()), border: Border::default().rounded(9), ..Default::default() }
    });
    let admin = btn(
        row![
            lock,
            column![
                text("Admin settings").size(14).font(bold()).color(t.text),
                text("Phone account, recording, accent, AI models. Password needed.").size(12).color(t.muted),
            ]
            .spacing(2)
            .width(Length::Fill),
            glyph(icons::CHEVRON_RIGHT, 14.0, t.muted),
        ]
        .spacing(12)
        .align_y(Alignment::Center),
    )
    .width(Length::Fill)
    .padding(14)
    .on_press(m(PhoneMsg::AdminSettings))
    .style(style::outline);
    let footer = container(text(format!("ClearSpeak {} \u{00B7} Managed by your admin", env!("CARGO_PKG_VERSION"))).size(11).color(t.muted)).center_x(Length::Fill);
    column![
        page_head(state, "Settings", m(PhoneMsg::ShowPage(Page::Phone)), None),
        scrollable(column![mic, speaker, calls, admin, footer].spacing(12)).height(Length::Fill).on_scroll(|_| Message::Scrolled),
    ]
    .spacing(12)
    .into()
}

fn admin_page(state: &MainState) -> Element<'_, Message> {
    let p = &state.phone;
    let t = style::tokens_for(state.settings.theme_dark);
    let dark = state.settings.theme_dark;
    let (wbg, wfg) = tint(dark, ChipKind::Warn);
    let banner = container(text("Unlocked. Locks again after 5 minutes without use.").size(12).color(wfg))
        .padding([8, 12])
        .width(Length::Fill)
        .style(move |_| container::Style { background: Some(wbg.into()), border: Border::default().rounded(9), ..Default::default() });
    let lock_btn: Element<'_, Message> = btn(row![glyph(icons::LOCK, 13.0, t.text), text("Lock").size(12).font(bold())].spacing(5).align_y(Alignment::Center))
        .padding([5, 10])
        .on_press(m(PhoneMsg::LockAdmin))
        .style(style::outline)
        .into();

    let a = &p.account;
    let field = |label: &'static str, ph: &'static str, value: &str, secure: bool, msg: fn(String) -> PhoneMsg| -> Element<'static, Message> {
        row![
            text(label).size(13).width(Length::Fixed(104.0)),
            text_input(ph, value).on_input(move |s| m(msg(s))).secure(secure).padding([7, 10]).size(13),
        ]
        .spacing(8)
        .align_y(Alignment::Center)
        .into()
    };
    let mut sip = column![btn(
        row![
            column![text("Phone account (SIP)").size(14).font(bold()).color(t.text), text("Extension, server, codecs").size(12).color(t.muted)].spacing(2).width(Length::Fill),
            glyph(if p.sip_open { icons::CHEVRON_DOWN } else { icons::CHEVRON_RIGHT }, 14.0, t.muted),
        ]
        .align_y(Alignment::Center),
    )
    .width(Length::Fill)
    .padding(0)
    .on_press(m(PhoneMsg::ToggleSipOpen))
    .style(style::text_button)]
    .spacing(10);
    if p.sip_open {
        let mut transports = row![text("Transport").size(13).width(Length::Fixed(104.0))].spacing(6).align_y(Alignment::Center);
        for tr in sip_phone::Transport::ALL {
            if tr == sip_phone::Transport::Tls {
                continue;
            }
            transports = transports.push(btn(text(tr.label()).size(12)).padding([5, 12]).on_press(m(PhoneMsg::AccountTransport(tr))).style(style::tile(a.transport == tr)));
        }
        let reg_color = match p.snap.reg {
            RegState::On => t.success,
            RegState::SigningIn => t.warning,
            RegState::Failed => t.danger,
            RegState::Off => t.muted,
        };
        let reg_text = if p.snap.reg_text.is_empty() { "Not signed in".to_string() } else { p.snap.reg_text.clone() };
        let action: Element<'_, Message> = match p.snap.reg {
            RegState::Off | RegState::Failed => btn(text("Save and sign in").size(12).font(bold())).padding([7, 14]).on_press(m(PhoneMsg::SignIn)).style(style::primary).into(),
            _ => row![
                btn(text("Save").size(12).font(bold())).padding([7, 14]).on_press(m(PhoneMsg::SignIn)).style(style::primary),
                btn(text("Sign out").size(12)).padding([7, 12]).on_press(m(PhoneMsg::SignOut)).style(style::outline),
            ]
            .spacing(6)
            .into(),
        };
        sip = sip
            .push(container(space()).width(Length::Fill).height(1).style(style::rule_line))
            .push(field("Extension", "e.g. 1001", &a.user, false, PhoneMsg::AccountUser))
            .push(field("Server / PBX", "pbx.example.com", &a.server, false, PhoneMsg::AccountServer))
            .push(field("Password", "SIP password", &a.password, true, PhoneMsg::AccountPassword))
            .push(field("Auth user", "Only if different", &a.auth_user, false, PhoneMsg::AccountAuthUser))
            .push(field("Display name", "Shown to callees", &a.display_name, false, PhoneMsg::AccountName))
            .push(transports)
            .push(
                row![
                    text("Codecs").size(13).width(Length::Fixed(104.0)),
                    text(if a.opus { "Opus, G.711" } else { "G.711 only" }).size(13).width(Length::Fill),
                    toggler(a.opus).on_toggle(|v| m(PhoneMsg::AccountOpus(v))).size(20).style(style::toggle),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            )
            .push(row![text(reg_text).size(12).color(reg_color).width(Length::Fill), action].spacing(8).align_y(Alignment::Center));
    }
    let link = |title: &'static str, sub: &'static str, tab: Tab| -> Element<'static, Message> {
        btn(
            row![
                column![text(title).size(14).font(bold()).color(t.text), text(sub).size(12).color(t.muted)].spacing(2).width(Length::Fill),
                glyph(icons::CHEVRON_RIGHT, 14.0, t.muted),
            ]
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .padding(14)
        .on_press(Message::OpenFullAt(tab))
        .style(style::outline)
        .into()
    };
    let reset_label = if state.reset_armed { "Press again to reset" } else { "Reset defaults" };
    let danger = t.danger;
    let mut body = column![
        banner,
        section(sip.into()),
        link("Recording & transcript", "Per-call files and where they go", Tab::Recording),
        link("Noise & accent", "Models and accent voice", Tab::Microphone),
        link("Contacts & full phone", "Groups, six lines, call history", Tab::Phone),
        link("ClearSpeak server & licence", "Admin server and licence", Tab::Profile),
        row![
            btn(container(text("Export logs").size(13).font(bold())).center_x(Length::Fill)).width(Length::Fill).padding([10, 0]).on_press(Message::ExportLogs).style(style::outline),
            btn(container(text(reset_label).size(13).font(bold()).color(danger)).center_x(Length::Fill))
                .width(Length::Fill)
                .padding([10, 0])
                .on_press(Message::ResetDefaults)
                .style(style::outline),
        ]
        .spacing(10),
    ]
    .spacing(12);
    if let Some(n) = &state.diag_note {
        body = body.push(text(n.clone()).size(12).color(t.muted));
    }
    column![
        page_head(state, "Admin settings", m(PhoneMsg::ShowPage(Page::Settings)), Some(lock_btn)),
        scrollable(body).height(Length::Fill).on_scroll(|_| Message::Scrolled),
    ]
    .spacing(12)
    .into()
}

// ----------------------------------------------------------------------------------------------- the panel

fn panel(state: &MainState) -> Element<'_, Message> {
    let p = &state.phone;
    let t = style::tokens_for(state.settings.theme_dark);
    let dark = state.settings.theme_dark;
    let to_ask = state.live_form.as_ref().map_or(0, |lf| lf.form.iter().filter(|f| lf.value(&f.key).is_empty()).count());
    let seg = |label: &'static str, tab: PanelTab, count: usize| -> Element<'static, Message> {
        let on = p.panel_tab == tab;
        let (sbg, sfg) = tint(dark, ChipKind::Warn);
        let mut face = row![text(label).size(13).font(if on { bold() } else { iced::Font::DEFAULT })].spacing(6).align_y(Alignment::Center);
        if count > 0 {
            face = face.push(container(text(count.to_string()).size(10).font(bold()).color(sfg)).padding([1, 6]).style(move |_| container::Style {
                background: Some(sbg.into()),
                border: Border::default().rounded(8),
                ..Default::default()
            }));
        }
        let (surface, ink, muted) = (t.surface, t.text, t.muted_strong);
        button(container(face).center_x(Length::Fill))
            .width(Length::Fill)
            .padding([7, 0])
            .on_press(m(PhoneMsg::PanelTab(tab)))
            .style(move |_, _| button::Style {
                background: on.then(|| surface.into()),
                text_color: if on { ink } else { muted },
                border: Border { radius: 8.0.into(), ..Default::default() },
                ..Default::default()
            })
            .into()
    };
    let soft = t.soft;
    let segs = container(row![seg("History", PanelTab::History, 0), seg("Contacts", PanelTab::Contacts, 0), seg("Form", PanelTab::Form, to_ask)].spacing(4))
        .padding(3)
        .style(move |_| container::Style { background: Some(soft.into()), border: Border::default().rounded(10), ..Default::default() });
    let head = row![
        text("Calls & contacts").size(16).font(bold()),
        space().width(Length::Fill),
        icon_btn(state, icons::CLOSE, m(PhoneMsg::TogglePanel)),
    ]
    .align_y(Alignment::Center);
    let body = match p.panel_tab {
        PanelTab::History => history(state),
        PanelTab::Contacts => contacts(state),
        PanelTab::Form => form(state),
    };
    let (bg, line) = (t.page, t.line);
    container(column![head, segs, body].spacing(12))
        .padding(14)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(move |_| container::Style { background: Some(bg.into()), border: Border { color: line, width: 1.0, radius: 16.0.into() }, ..Default::default() })
        .into()
}

fn search_box<'a>(state: &'a MainState, placeholder: &'static str) -> Element<'a, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    container(
        row![
            glyph(icons::SEARCH, 15.0, t.muted),
            text_input(placeholder, &state.phone.search).on_input(|s| m(PhoneMsg::Search(s))).size(13).padding([7, 0]).style(style::bare_input),
        ]
        .spacing(8)
        .align_y(Alignment::Center),
    )
    .padding([2, 12])
    .style(style::card)
    .into()
}

fn history(state: &MainState) -> Element<'_, Message> {
    let p = &state.phone;
    let t = style::tokens_for(state.settings.theme_dark);
    let dark = state.settings.theme_dark;
    let now = now_secs();
    let midnight = crate::voice_test::local_midnight(now);
    let q = p.search.trim().to_lowercase();
    let mut filters = row![].spacing(6);
    for f in Filter::ALL {
        filters = filters.push(btn(text(f.label()).size(12)).padding([5, 11]).on_press(m(PhoneMsg::Filter(f))).style(style::tile(p.filter == f)));
    }
    let today: Vec<&CallRecord> = p.snap.history.iter().filter(|h| h.at_secs >= midnight).collect();
    let shown: Vec<&CallRecord> = p
        .snap
        .history
        .iter()
        .filter(|h| p.see_all || h.at_secs >= midnight)
        .filter(|h| p.filter.keeps(h.direction))
        .filter(|h| q.is_empty() || h.number.to_lowercase().contains(&q) || h.name.to_lowercase().contains(&q))
        .collect();
    let mut list = column![text(if p.see_all { "ALL CALLS" } else { "TODAY" }).size(11).font(bold()).color(t.muted)].spacing(10);
    if shown.is_empty() {
        list = list.push(text(if p.snap.history.is_empty() { "No calls yet." } else { "No calls match." }).size(13).color(t.muted));
    }
    for h in shown.into_iter().take(100) {
        let (icon, word, kind) = match h.direction {
            Direction::Incoming => (icons::ARROW_IN, "Answered", ChipKind::Ok),
            Direction::Outgoing => (icons::ARROW_OUT, "Outgoing", ChipKind::Off),
            Direction::Missed => (icons::ARROW_MISSED, "Missed", ChipKind::Bad),
            Direction::Declined => (icons::ARROW_MISSED, "Declined", ChipKind::Warn),
        };
        let (bg, fg) = tint(dark, kind);
        let circle = container(glyph(icon, 15.0, fg)).width(36).height(36).center_x(Length::Fixed(36.0)).center_y(Length::Fixed(36.0)).style(move |_| {
            container::Style { background: Some(bg.into()), border: Border::default().rounded(18), ..Default::default() }
        });
        let mut detail = vec![time_of(h.at_secs, midnight)];
        if h.secs > 0 {
            detail.push(talk_time(h.secs));
        } else if h.ring_secs > 0 && h.direction != Direction::Outgoing {
            detail.push(format!("rang {} s", h.ring_secs));
        }
        let note = h.note.split(" \u{00B7} ").find(|n| !n.starts_with("Recorded")).unwrap_or("").to_string();
        if !note.is_empty() && h.secs == 0 {
            detail.push(note);
        }
        let name = contact_name(state, &h.number).or_else(|| (!h.name.is_empty()).then(|| h.name.clone()));
        let title = match &name {
            Some(n) => format!("{n} ({})", h.number),
            None => h.number.clone(),
        };
        let missed = matches!(h.direction, Direction::Missed);
        let (gbg, gfg) = tint(dark, ChipKind::Ok);
        list = list.push(
            row![
                circle,
                column![
                    text(title).size(14).font(bold()).color(if missed { fg } else { t.text }),
                    row![text(word).size(12).font(bold()).color(fg), text(format!("\u{00B7} {}", detail.join(" \u{00B7} "))).size(12).color(t.muted)].spacing(4),
                ]
                .spacing(2)
                .width(Length::Fill),
                round(icons::PHONE, 34.0, gbg, gfg, Some(m(PhoneMsg::CallNumber(h.number.clone())))),
            ]
            .spacing(10)
            .align_y(Alignment::Center),
        );
    }
    let count = |d: Direction| today.iter().filter(|h| h.direction == d).count();
    let footer = row![
        text(format!("Today: {} answered \u{00B7} {} missed \u{00B7} {} declined", count(Direction::Incoming), count(Direction::Missed), count(Direction::Declined)))
            .size(12)
            .color(t.muted)
            .width(Length::Fill),
        btn(text(if p.see_all { "Today" } else { "See all" }).size(12).font(bold()).color(t.primary)).padding([2, 4]).on_press(m(PhoneMsg::SeeAll)).style(style::text_button),
    ]
    .align_y(Alignment::Center);
    column![
        search_box(state, "Search number"),
        filters,
        scrollable(list).height(Length::Fill).on_scroll(|_| Message::Scrolled),
        container(space()).width(Length::Fill).height(1).style(style::rule_line),
        footer
    ]
    .spacing(10)
    .height(Length::Fill)
    .into()
}

fn initials(name: &str) -> String {
    name.split_whitespace().filter_map(|w| w.chars().next()).take(2).collect::<String>().to_uppercase()
}

fn contacts(state: &MainState) -> Element<'_, Message> {
    let p = &state.phone;
    let t = style::tokens_for(state.settings.theme_dark);
    let dark = state.settings.theme_dark;
    let q = p.search.trim().to_lowercase();
    let talking = p.snap.talking();
    let mut list = column![].spacing(10);
    let mut any = false;
    for group in crate::settings::CONTACT_GROUPS {
        let members: Vec<&crate::settings::PhoneContact> = state
            .settings
            .phone_contacts
            .iter()
            .filter(|c| c.group == group || (group == "My team" && !crate::settings::CONTACT_GROUPS.contains(&c.group.as_str())))
            .filter(|c| q.is_empty() || c.name.to_lowercase().contains(&q) || c.number.contains(&q))
            .collect();
        if members.is_empty() {
            continue;
        }
        any = true;
        list = list.push(text(group.to_uppercase()).size(11).font(bold()).color(t.muted));
        for c in members {
            let presence = p.snap.presence_of(&c.number);
            let (abg, afg) = tint(dark, ChipKind::Off);
            let mut av = stack![container(text(initials(&c.name)).size(12).font(bold()).color(afg))
                .width(36)
                .height(36)
                .center_x(Length::Fixed(36.0))
                .center_y(Length::Fixed(36.0))
                .style(move |_| container::Style { background: Some(abg.into()), border: Border::default().rounded(18), ..Default::default() })];
            if let Some(dot) = presence_color(dark, presence) {
                let ring = t.page;
                av = av.push(
                    container(container(space()).width(10).height(10).style(move |_| container::Style {
                        background: Some(dot.into()),
                        border: Border { color: ring, width: 2.0, radius: 5.0.into() },
                        ..Default::default()
                    }))
                    .width(36)
                    .height(36)
                    .align_x(iced::alignment::Horizontal::Right)
                    .align_y(iced::alignment::Vertical::Bottom),
                );
            }
            let mut sub = format!("Ext {}", c.number);
            let word = presence_word(presence);
            if !word.is_empty() {
                sub = format!("{sub} \u{00B7} {word}");
            }
            let (gbg, gfg) = tint(dark, ChipKind::Ok);
            let mut r = row![av, column![text(c.name.clone()).size(14).font(bold()), text(sub).size(12).color(t.muted)].spacing(2).width(Length::Fill)]
                .spacing(10)
                .align_y(Alignment::Center);
            if talking {
                r = r.push(round(icons::TRANSFER, 34.0, t.soft, t.primary, Some(m(PhoneMsg::QuickTransfer(c.number.clone())))));
            }
            r = r.push(round(icons::PHONE, 34.0, gbg, gfg, Some(m(PhoneMsg::CallNumber(c.number.clone())))));
            list = list.push(r);
        }
    }
    if !any {
        list = list.push(
            text(if state.settings.phone_contacts.is_empty() { "No contacts yet. Add colleagues below." } else { "No contacts match." }).size(13).color(t.muted),
        );
    }
    let groups: Vec<String> = crate::settings::CONTACT_GROUPS.iter().map(|g| g.to_string()).collect();
    let add = column![
        row![
            text_input("Name", &p.new_contact_name).on_input(|s| m(PhoneMsg::ContactName(s))).padding([7, 9]).size(12),
            text_input("Ext / number", &p.new_contact_number)
                .on_input(|s| m(PhoneMsg::ContactNumber(s)))
                .on_submit(m(PhoneMsg::AddContact))
                .padding([7, 9])
                .size(12),
        ]
        .spacing(6),
        row![
            iced::widget::pick_list(groups, Some(p.new_contact_group.clone()), |g| m(PhoneMsg::ContactGroup(g)))
                .padding([6, 9])
                .text_size(12)
                .width(Length::Fill)
                .style(style::select),
            btn(text("Add").size(12).font(bold())).padding([7, 16]).on_press(m(PhoneMsg::AddContact)).style(style::primary),
        ]
        .spacing(6)
        .align_y(Alignment::Center),
    ]
    .spacing(6);
    column![search_box(state, "Search name or extension"), scrollable(list).height(Length::Fill).on_scroll(|_| Message::Scrolled), add]
        .spacing(10)
        .height(Length::Fill)
        .into()
}

fn form(state: &MainState) -> Element<'_, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let dark = state.settings.theme_dark;
    let on = crate::call_form::enabled(state.handles.server().rules.call_form, state.settings.call_form_on);
    let Some(lf) = state.live_form.as_ref().filter(|_| on) else {
        return text(if on { "The form starts with the next call." } else { "The call form is switched off (Admin settings)." }).size(13).color(t.muted).into();
    };
    let total = lf.form.len();
    let filled = lf.form.iter().filter(|f| !lf.value(&f.key).is_empty()).count();
    let transcript_on = locked_or(state.handles.server().rules.transcript, state.settings.transcript_on);
    let status = if !transcript_on {
        "Needs the live transcript"
    } else if lf.in_call {
        "Filling from live transcript"
    } else {
        "From the last call"
    };
    let mut col = column![
        row![
            text("\u{25CF}").size(9).color(if lf.in_call { t.danger } else { t.muted }),
            text(status).size(12).color(t.muted_strong).width(Length::Fill),
            text(format!("{filled} of {total}")).size(12).font(bold()),
        ]
        .spacing(6)
        .align_y(Alignment::Center),
        progress_bar(0.0..=total.max(1) as f32, filled as f32).girth(Length::Fixed(6.0)).style(style::meter),
    ]
    .spacing(10);
    let missing: Vec<&crate::call_form::Field> = lf.form.iter().filter(|f| lf.value(&f.key).is_empty()).collect();
    if !missing.is_empty() {
        let (wbg, wfg) = tint(dark, ChipKind::Warn);
        let mut ask = column![text(format!("Still to ask ({})", missing.len())).size(12).font(bold()).color(wfg)].spacing(6);
        for f in missing.iter().take(4) {
            ask = ask.push(column![text(f.label.clone()).size(12).font(bold()).color(t.text), text(f.description.clone()).size(11).color(t.muted_strong)].spacing(1));
        }
        col = col.push(container(ask).padding(10).width(Length::Fill).style(move |_| container::Style {
            background: Some(wbg.into()),
            border: Border::default().rounded(10),
            ..Default::default()
        }));
    }
    for f in &lf.form {
        let value = lf.value(&f.key);
        let tag = if lf.edits.contains_key(&f.key) {
            badge("Typed", ChipKind::Off, dark)
        } else if value.is_empty() {
            badge("Ask", ChipKind::Warn, dark)
        } else {
            badge("Heard", ChipKind::Ok, dark)
        };
        let key = f.key.clone();
        let hint = if f.options.is_empty() { "Not heard yet".to_string() } else { f.options.join(" / ") };
        col = col.push(
            column![
                row![text(f.label.clone()).size(12).color(t.muted_strong).width(Length::Fill), tag].align_y(Alignment::Center),
                row![
                    text_input(&hint, &value).on_input(move |v| Message::LiveFormEdit(key.clone(), v)).padding([7, 10]).size(13),
                    round(icons::COPY, 30.0, t.soft, t.muted_strong, (!value.is_empty()).then(|| Message::CopyLiveValue(value.clone()))),
                ]
                .spacing(6)
                .align_y(Alignment::Center),
            ]
            .spacing(4),
        );
    }
    let mut footer = column![row![
        btn(container(text("Copy all").size(13).font(bold())).center_x(Length::Fill)).width(Length::Fill).padding([10, 0]).on_press(Message::CopyLiveForm).style(style::outline),
        btn(container(text("Save to call").size(13).font(bold()).color(Color::WHITE)).center_x(Length::Fill))
            .width(Length::Fill)
            .padding([10, 0])
            .on_press(m(PhoneMsg::SaveLiveForm))
            .style(style::primary),
    ]
    .spacing(8)]
    .spacing(6);
    if let Some((n, _)) = &state.phone.form_note {
        footer = footer.push(text(n.clone()).size(12).color(t.muted));
    }
    column![scrollable(col).height(Length::Fill).on_scroll(|_| Message::Scrolled), footer].spacing(10).height(Length::Fill).into()
}

// ----------------------------------------------------------------------------------------------- the pop-up

/// The incoming-call pop-up (bottom-right, on top): ringing, on the call, then hung up / missed.
fn popup(state: &MainState) -> Element<'_, Message> {
    let p = &state.phone;
    let t = style::tokens_for(state.settings.theme_dark);
    let dark = state.settings.theme_dark;
    let ringing = p.snap.ringing_line();
    let talking_line = p.snap.lines.iter().position(|l| matches!(l.state, LineState::Connected | LineState::Held | LineState::Calling));
    let (status, color, name, number, line): (String, Color, String, String, Option<usize>) = if let Some(i) = ringing {
        let l = p.line(i);
        ("Incoming call".into(), t.primary, contact_name(state, &l.remote).unwrap_or_else(|| who(&l)), l.remote.clone(), Some(i))
    } else if let Some(i) = talking_line {
        let l = p.line(i);
        let s = if l.state == LineState::Held { format!("On hold \u{00B7} {}", clock(l.connected_secs)) } else { format!("On a call \u{00B7} {}", clock(l.connected_secs)) };
        (s, if l.state == LineState::Held { t.warning } else { t.success }, contact_name(state, &l.remote).unwrap_or_else(|| who(&l)), l.remote.clone(), Some(i))
    } else if let Some((rec, _)) = &p.ended {
        let (title, kind) = ended_title(rec);
        let name = contact_name(state, &rec.number).unwrap_or_else(|| if rec.name.is_empty() { rec.number.clone() } else { rec.name.clone() });
        (title, tint(dark, kind).1, name, rec.number.clone(), None)
    } else {
        ("No call".into(), t.muted, "ClearSpeak phone".into(), String::new(), None)
    };
    let mut sub = Vec::new();
    if !number.is_empty() && number != name {
        sub.push(number.clone());
    }
    if let Some(i) = line {
        sub.push(format!("Line {}", i + 1));
    }
    let on = on_for_call(state);
    if !on.is_empty() && ringing.is_some() {
        sub.push(format!("{} on", on.iter().map(|s| if *s == "Recording" { "Rec" } else { *s }).collect::<Vec<_>>().join(", ")));
    } else if let Some((rec, _)) = p.ended.as_ref().filter(|_| line.is_none()) {
        if rec.secs > 0 {
            sub.push(clock(rec.secs));
        } else if rec.ring_secs > 0 {
            sub.push(format!("rang {} s", rec.ring_secs));
        }
    }
    let head = row![
        tabs::logo_mark(dark, 16.0),
        text("ClearSpeak").size(12).font(bold()),
        text("\u{00B7}").size(12).color(t.muted),
        text(status).size(12).font(bold()).color(color).width(Length::Fill),
        icon_btn(state, icons::EXPAND, m(PhoneMsg::ExpandPopup)),
    ]
    .spacing(6)
    .align_y(Alignment::Center);
    let who_row = row![
        avatar(state, 34.0),
        column![text(name).size(17).font(bold()), text(sub.join(" \u{00B7} ")).size(12).color(t.muted)].spacing(2).width(Length::Fill),
    ]
    .spacing(10)
    .align_y(Alignment::Center);
    let wide = |icon: &'static [u8], label: &'static str, bg: Color, msg: Message| -> Element<'static, Message> {
        button(container(row![glyph(icon, 16.0, Color::WHITE), text(label).size(14).font(bold()).color(Color::WHITE)].spacing(8).align_y(Alignment::Center)).center_x(Length::Fill))
            .width(Length::Fill)
            .padding([11, 0])
            .on_press(msg)
            .style(move |_, status| button::Style {
                background: Some(if matches!(status, button::Status::Hovered | button::Status::Pressed) { Color { a: 0.85, ..bg } } else { bg }.into()),
                border: Border { radius: 10.0.into(), ..Default::default() },
                ..Default::default()
            })
            .into()
    };
    let buttons: Element<'_, Message> = if let Some(i) = ringing {
        row![wide(icons::HANG_UP, "Decline", RED, m(PhoneMsg::Decline(i))), wide(icons::PHONE, "Answer", GREEN, m(PhoneMsg::Answer(i)))].spacing(10).into()
    } else if let Some(i) = talking_line {
        let l = p.line(i);
        let small = |icon: &'static [u8], label: &'static str, on: bool, msg: Message| -> Element<'static, Message> {
            btn(column![glyph(icon, 15.0, if on { t.primary } else { t.text }), text(label).size(11)].spacing(2).align_x(Alignment::Center).width(Length::Fill))
                .width(Length::Fill)
                .padding([6, 0])
                .on_press(msg)
                .style(style::tile(on))
                .into()
        };
        row![
            small(if p.snap.muted { icons::MIC_OFF } else { icons::MIC }, "Mute", p.snap.muted, m(PhoneMsg::Mute)),
            small(icons::PAUSE, "Hold", l.state == LineState::Held, m(PhoneMsg::Hold)),
            small(icons::MORE, "More", false, m(PhoneMsg::ExpandPopup)),
            container(round(icons::HANG_UP, 44.0, RED, Color::WHITE, Some(m(PhoneMsg::Hangup)))).width(Length::Fill).center_x(Length::Fill),
        ]
        .spacing(8)
        .align_y(Alignment::Center)
        .into()
    } else {
        let mut r = row![btn(container(text("Dismiss").size(14).font(bold())).center_x(Length::Fill)).width(Length::Fill).padding([11, 0]).on_press(m(PhoneMsg::DismissPopup)).style(style::outline)]
            .spacing(10);
        if !number.is_empty() {
            r = r.push(wide(icons::PHONE, "Call back", t.primary, m(PhoneMsg::CallNumber(number.clone()))));
        }
        r.into()
    };
    let (bg, line_c) = (t.surface, t.line);
    let body = container(column![head, who_row, buttons].spacing(12)).padding(14).width(Length::Fill).height(Length::Fill).style(move |_| container::Style {
        background: Some(bg.into()),
        border: Border { color: line_c, width: 1.0, radius: 14.0.into() },
        ..Default::default()
    });
    mouse_area(container(body).padding(4)).on_press(Message::DragWindow).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(direction: Direction, secs: u32, they_ended: bool, note: &str) -> CallRecord {
        CallRecord { id: 1, number: "2002".into(), name: String::new(), direction, at_secs: 0, secs, ring_secs: 0, note: note.into(), they_ended }
    }

    #[test]
    fn ended_titles() {
        assert_eq!(ended_title(&rec(Direction::Incoming, 30, true, "")).0, "Caller hung up");
        assert_eq!(ended_title(&rec(Direction::Incoming, 30, false, "")).0, "Call ended");
        assert_eq!(ended_title(&rec(Direction::Missed, 0, true, "")).0, "Missed call");
        assert_eq!(ended_title(&rec(Direction::Declined, 0, false, "DND was on")).0, "Call declined");
        assert_eq!(ended_title(&rec(Direction::Outgoing, 0, false, "Busy")).0, "Busy");
        assert_eq!(ended_title(&rec(Direction::Outgoing, 0, false, "Cancelled")).0, "Call cancelled");
        assert_eq!(ended_title(&rec(Direction::Outgoing, 12, false, "Transferred to 1003")).0, "Transferred to 1003");
    }

    #[test]
    fn times_and_names() {
        assert_eq!(time_of(1_000 + 3600 * 10 + 120, 1_000), "10:02");
        assert_eq!(time_of(50_000, 100_000), "Yesterday");
        assert_eq!(time_of(500, 100_000), "2 d ago");
        assert_eq!(talk_time(252), "4m 12s");
        assert_eq!(talk_time(25), "25 s");
        assert_eq!(initials("Front desk"), "FD");
        assert_eq!(initials("queue"), "Q");
    }

    #[test]
    fn filters_sort_calls() {
        assert!(Filter::Missed.keeps(Direction::Declined));
        assert!(Filter::Missed.keeps(Direction::Missed));
        assert!(!Filter::Answered.keeps(Direction::Outgoing));
        assert!(Filter::All.keeps(Direction::Outgoing));
    }
}
