//! The tabbed full window (Home / Microphone / Call audio / Transcript / Devices / Advanced) and the compact bar.
//! Every control here already existed in the old single-page `view_main`; this only reorganises them and adds the
//! header chip, Mute button, profile picker, transcript tools and the Advanced diagnostics. All messages go through
//! the same `update_main` handlers as before.

use super::{MainState, Message, BVC_BACKEND_NAMES, SPEAKER_BVC_BACKEND_NAMES};
use crate::shared::{studio_preset_from_index, studio_preset_name, STUDIO_PRESET_NAMES};
use crate::status_ui::{status_color, status_label};
use crate::ui_logic::{self, MicSnapshot, StatusChip, Tab};
use super::style::{self, button as btn};
use iced::widget::{button, column, container, image, pick_list, progress_bar, row, scrollable, svg, text, text_input, toggler};
use crate::shared::DeviceOption;
use dsp_core::RealtimeStatus;
use iced::{Color, Element, Length};
use tse_engine::BvcBackend;

fn grey() -> Color {
    Color::from_rgb(0.55, 0.55, 0.55)
}


fn red() -> Color {
    Color::from_rgb(0.85, 0.2, 0.2)
}

const LOGO_MARK_PNG: &[u8] = include_bytes!("../../assets/logo_mark.png");
const LOGO_WORD_LIGHT_PNG: &[u8] = include_bytes!("../../assets/logo_word_light.png");
const LOGO_WORD_DARK_PNG: &[u8] = include_bytes!("../../assets/logo_word_dark.png");
/// Width / height of the ClearSpeak wordmark pictures (902 x 190; made by `assets/brand` -> transparent PNGs).
const WORD_ASPECT: f32 = 902.0 / 190.0;

// `image::Handle::from_bytes` makes a new texture id on every call, so each picture is built once and cloned.
static MARK_HANDLE: std::sync::OnceLock<image::Handle> = std::sync::OnceLock::new();
static WORD_LIGHT_HANDLE: std::sync::OnceLock<image::Handle> = std::sync::OnceLock::new();
static WORD_DARK_HANDLE: std::sync::OnceLock<image::Handle> = std::sync::OnceLock::new();

/// The ClearSpeak mark (the C with the sound bars).
pub fn logo_mark<'a>(_dark: bool, size: f32) -> Element<'a, Message> {
    image(MARK_HANDLE.get_or_init(|| image::Handle::from_bytes(LOGO_MARK_PNG)).clone()).width(size).height(size).into()
}

/// The mark plus the "ClearSpeak by CitrusIQ" wordmark: navy and blue on light, white and blue on dark.
pub fn logo_with_wordmark<'a>(dark: bool, size: f32) -> Element<'a, Message> {
    let handle = if dark {
        WORD_DARK_HANDLE.get_or_init(|| image::Handle::from_bytes(LOGO_WORD_DARK_PNG))
    } else {
        WORD_LIGHT_HANDLE.get_or_init(|| image::Handle::from_bytes(LOGO_WORD_LIGHT_PNG))
    };
    image(handle.clone()).width(size * WORD_ASPECT).height(size).into()
}

/// A line icon tinted with `color`.
pub(super) fn glyph_icon<'a>(bytes: &'static [u8], size: f32, color: Color) -> Element<'a, Message> {
    svg(svg::Handle::from_memory(bytes)).width(size).height(size).style(move |_, _| svg::Style { color: Some(color) }).into()
}

/// (background, text) for a chip, using the prototype's light and dark tokens.
fn chip_colors(kind: ChipKind, dark: bool) -> (Color, Color) {
    let hex = |v: u32| Color::from_rgb8((v >> 16) as u8, (v >> 8) as u8, v as u8);
    match (kind, dark) {
        (ChipKind::Ok, false) => (hex(0xE5F6EE), hex(0x1A6A44)),
        (ChipKind::Ok, true) => (hex(0x0E3324), hex(0x6FDCA5)),
        (ChipKind::Warn, false) => (hex(0xFFF4DC), hex(0x6E4300)),
        (ChipKind::Warn, true) => (hex(0x33260A), hex(0xF5C76A)),
        (ChipKind::Off, false) => (hex(0xECEFF4), hex(0x4A5368)),
        (ChipKind::Off, true) => (hex(0x1E2936), hex(0xB3BFCD)),
        (ChipKind::Bad, false) => (hex(0xFDECEA), hex(0xA1231B)),
        (ChipKind::Bad, true) => (hex(0x3D1517), hex(0xFF8F85)),
    }
}

#[derive(Clone, Copy)]
pub(super) enum ChipKind {
    Ok,
    Warn,
    Off,
    Bad,
}

fn chip_kind(chip: StatusChip) -> ChipKind {
    match chip {
        StatusChip::Protected => ChipKind::Ok,
        StatusChip::CallAudioNotSetUp => ChipKind::Warn,
        StatusChip::Paused => ChipKind::Off,
        StatusChip::Muted => ChipKind::Bad,
    }
}

pub(super) fn chip<'a>(label: &'a str, kind: ChipKind, dark: bool) -> Element<'a, Message> {
    let (bg, fg) = chip_colors(kind, dark);
    container(
        row![text("\u{25CF}").size(8).color(fg), text(label).size(11).font(iced::Font { weight: iced::font::Weight::Bold, ..iced::Font::DEFAULT })]
            .spacing(6)
            .align_y(iced::Alignment::Center),
    )
    .padding([4, 11])
    .style(move |_| container::Style {
        background: Some(bg.into()),
        text_color: Some(fg),
        border: iced::Border::default().rounded(14),
        ..container::Style::default()
    })
    .into()
}

fn any_mic_stage_on(state: &MainState) -> bool {
    let h = &state.handles;
    h.mic_noise.is_on() || h.mic_bvc.is_on() || h.mic_voice_gate.is_on() || h.mic_studio.is_on() || state.settings.accent_on
}

/// Call audio as it is now: locked on or off by the admin, else the agent's switch.
pub fn call_audio_now(state: &MainState) -> bool {
    crate::license_gate::locked_or(state.handles.server().rules.call_audio, state.settings.call_audio_on)
}

/// The listening-exposure display as it is now: locked by the admin, else the agent's switch.
pub fn exposure_now(state: &MainState) -> bool {
    crate::license_gate::locked_or(state.handles.server().rules.exposure_meter, state.settings.exposure_meter_on)
}

/// The call-audio path is switched on and has a source to listen to.
fn speaker_ready(state: &MainState) -> bool {
    call_audio_now(state) && state.settings.virtual_speaker_source_id.is_some()
}

pub fn current_chip(state: &MainState) -> StatusChip {
    // Call audio switched off on purpose is not a problem, so it never shows "Call audio not set up".
    ui_logic::status_chip(state.handles.mic_master_enabled.is_on(), any_mic_stage_on(state), !call_audio_now(state) || speaker_ready(state))
}

fn mic_snapshot(state: &MainState) -> MicSnapshot {
    let h = &state.handles;
    MicSnapshot {
        noise: h.mic_noise.is_on(),
        voice_gate: h.mic_voice_gate.is_on(),
        studio: h.mic_studio.is_on(),
        studio_preset: studio_preset_name(studio_preset_from_index(h.mic_studio_preset.load())),
        bvc_on: h.mic_bvc.is_on(),
        bvc_backend: BvcBackend::from_index(h.bvc_backend.load()).name(),
        echo: h.echo_cancel.is_on(),
        transcript: state.settings.transcript_on,
        call_audio: call_audio_now(state),
        call_cleaning: h.speaker_noise.is_on() || h.speaker_bvc.is_on() || h.speaker_studio.is_on(),
        monitor: h.monitor.is_on(),
        nc_allowed: allowed(state).nc,
        bvc_allowed: allowed(state).bvc,
    }
}

fn amber_text(dark: bool) -> Color {
    if dark { Color::from_rgb8(0xF6, 0xC4, 0x57) } else { Color::from_rgb8(0xA3, 0x6B, 0x12) }
}

fn bold() -> iced::Font {
    iced::Font { weight: iced::font::Weight::Bold, ..iced::Font::DEFAULT }
}

fn hrule<'a>() -> Element<'a, Message> {
    container(text("")).width(Length::Fill).height(1).style(style::rule_line).into()
}

fn vrule<'a>(height: f32) -> Element<'a, Message> {
    container(text("")).width(1).height(height).style(style::rule_line).into()
}

/// A white card with the page's padding.
fn card<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    container(content).padding(24).width(Length::Fill).style(style::card).into()
}

/// The soft tinted square with an icon at the left of a card heading.
fn badge<'a>(icon: &'static [u8], accent: style::Accent, dark: bool) -> Element<'a, Message> {
    let (bg, fg) = style::accent_colors(dark, accent);
    container(glyph_icon(icon, 19.0, fg))
        .width(38)
        .height(38)
        .center_x(Length::Fixed(38.0))
        .center_y(Length::Fixed(38.0))
        .style(move |_| container::Style {
            background: Some(bg.into()),
            border: iced::Border { radius: 11.0.into(), ..Default::default() },
            ..Default::default()
        })
        .into()
}

/// Icon badge, title (with an optional chip), subtitle, and an optional control at the right.
fn card_head<'a>(
    state: &MainState,
    icon: &'static [u8],
    accent: style::Accent,
    title: &'a str,
    chip_el: Option<Element<'a, Message>>,
    subtitle: &'a str,
    trailing: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let mut title_row = row![text(title).size(18)].spacing(10).align_y(iced::Alignment::Center);
    if let Some(c) = chip_el {
        title_row = title_row.push(c);
    }
    let mut head = row![
        badge(icon, accent, state.settings.theme_dark),
        column![title_row, text(subtitle).size(13).color(t.muted)].spacing(4).width(Length::Fill),
    ]
    .spacing(14)
    .align_y(iced::Alignment::Center);
    if let Some(tr) = trailing {
        head = head.push(tr);
    }
    head.into()
}

/// One setting: title and description at the left, a pill switch at the right.
/// "Saving CPU (level 2): ... paused" while low-end PC mode is holding stages back.
fn perf_text(state: &MainState, size: f32) -> Element<'static, Message> {
    let step = state.handles.perf_step.load();
    text(format!(
        "Saving CPU (level {step} of {}): {} paused until this PC catches up",
        crate::perf_governor::MAX_STEP,
        crate::perf_governor::step_pauses(step)
    ))
    .size(size)
    .color(amber_text(state.settings.theme_dark))
    .into()
}

/// "Ears today: 42% ..." coloured by how close the agent is to the daily limit; says when it is only an estimate.
fn exposure_text(state: &MainState, size: f32) -> Element<'static, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let ex = &state.handles.exposure;
    let pct = ex.dose_pct.load();
    let color = if pct >= ui_logic::EXPOSURE_LIMIT_PCT {
        t.danger
    } else if pct >= ui_logic::EXPOSURE_WARN_PCT {
        t.warning
    } else {
        t.muted
    };
    let mut line = ui_logic::exposure_line(pct, ex.shocks.load(std::sync::atomic::Ordering::Relaxed));
    if !ex.volume_known.load(std::sync::atomic::Ordering::Relaxed) {
        line.push_str(" (estimate, volume unknown)");
    }
    text(line).size(size).color(color).into()
}

fn setting_row<'a>(
    state: &MainState,
    title: &'a str,
    desc: Option<&'a str>,
    on: bool,
    msg: impl Fn(bool) -> Message + 'a,
) -> Element<'a, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let mut left = column![text(title).size(15)].spacing(4).width(Length::Fill);
    if let Some(d) = desc {
        left = left.push(text(d).size(13).color(t.muted));
    }
    row![left, toggler(on).on_toggle(msg).size(24).style(style::toggle)].spacing(16).align_y(iced::Alignment::Center).into()
}

/// A Bluetooth headset mic puts the earbuds into call mode (phone quality for the mic *and* what you hear). Shown
/// under the microphone picker while the mic in use is one. The engine's detection (name and 16 kHz rate) is the
/// reliable one; many earbuds ("Headset (realme Buds T310)") never say "Hands-Free" in their name.
fn bluetooth_hint(state: &MainState) -> Element<'static, Message> {
    let id = state.settings.physical_mic_device_id.as_deref().or(state.devices.default_capture.as_deref());
    let label = id.and_then(|id| state.devices.capture.iter().find(|d| d.id == id)).map(|d| d.label.as_str());
    let engine_says = state.handles.counters.hands_free.load(std::sync::atomic::Ordering::Relaxed);
    if engine_says || label.is_some_and(|l| audio_io::follow::is_hands_free(l, 0)) {
        let t = style::tokens_for(state.settings.theme_dark);
        let hint = text(ui_logic::bluetooth_hint_text(state.handles.mic_boost.load())).size(12).color(t.warning);
        match crate::device_rules::talk_mic_instead(&state.devices) {
            // One click: talk on the PC/USB mic, the earbuds go back to full-quality listening.
            Some(mic) => column![
                hint,
                btn(text(format!("Talk on {}", mic.label)).size(12).font(bold()).color(t.primary))
                    .padding([4, 0])
                    .on_press(Message::UseTalkMic(mic))
                    .style(style::text_button),
            ]
            .spacing(4)
            .into(),
            None => hint.into(),
        }
    } else {
        column![].into()
    }
}

/// Mic boost: an on/off switch with the current amount, and a slider (0..+24 dB) to drag. Used on the card and on
/// the Microphone tab (`label_size` matches the rows around it). The slider keeps its value while the switch is off.
fn mic_boost_control(state: &MainState, label_size: f32) -> Element<'static, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let on = state.settings.mic_boost_on;
    let db = state.settings.mic_boost_db.min(dsp_core::MIC_BOOST_MAX_DB);
    let amount = text(if on { format!("+{db} dB") } else { "Off".to_string() })
        .size(13)
        .color(if on { t.text } else { t.muted });
    column![
        row![
            text("Mic boost").size(label_size).color(t.muted),
            container(text("")).width(Length::Fill),
            amount,
            toggler(on).on_toggle(Message::ToggleMicBoost).size(20).style(style::toggle),
        ]
        .spacing(10)
        .align_y(iced::Alignment::Center),
        iced::widget::slider(0..=dsp_core::MIC_BOOST_MAX_DB, db, Message::SetMicBoostDb),
        text("For quiet mics such as Bluetooth earbuds. Drag to turn it on and set how much.").size(12).color(t.muted),
    ]
    .spacing(6)
    .into()
}

/// What the license allows on this PC now: nothing before sign-in.
pub(super) fn allowed(state: &MainState) -> crate::license_gate::Allowed {
    super::feature_allowed(state)
}

/// Why a feature is locked, in a few words.
fn locked_reason(state: &MainState) -> &'static str {
    if matches!(state.license_status, license::Status::Licensed(_)) && state.handles.server().rules.any_off() {
        "Turned off by your admin, or not in your license"
    } else if matches!(state.license_status, license::Status::Licensed(_)) {
        "Not included in your license"
    } else {
        "Sign in to use this"
    }
}

/// A setting the license does not include: shown off and dimmed, the switch does nothing.
fn locked_row<'a>(state: &MainState, title: &'a str) -> Element<'a, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let why = locked_reason(state);
    let row_el = row![
        column![text(title).size(15).color(t.muted), text(why).size(13).color(t.muted)].spacing(4).width(Length::Fill),
        toggler(false).size(24).style(style::toggle),
    ]
    .spacing(16)
    .align_y(iced::Alignment::Center);
    tip(row_el.into(), why, state.settings.theme_dark)
}

/// `setting_row` for a switch the admin may lock: locked, it shows the admin's value, greyed, with why.
fn admin_row<'a>(
    state: &MainState,
    mode: crate::license_gate::Mode,
    title: &'a str,
    desc: Option<&'a str>,
    on: bool,
    msg: impl Fn(bool) -> Message + 'a,
) -> Element<'a, Message> {
    use crate::license_gate::Mode;
    let why = match mode {
        Mode::Agent => return setting_row(state, title, desc, on, msg),
        Mode::On => "Kept on by your admin",
        Mode::Off => "Switched off by your admin",
    };
    let t = style::tokens_for(state.settings.theme_dark);
    row![
        column![text(title).size(15).color(t.muted), text(why).size(13).color(t.muted)].spacing(4).width(Length::Fill),
        toggler(mode == Mode::On).size(24).style(style::toggle),
    ]
    .spacing(16)
    .align_y(iced::Alignment::Center)
    .into()
}

/// The call-audio on/off switch: inert while the admin locks it.
fn call_audio_toggle<'a>(state: &MainState, size: f32) -> Element<'a, Message> {
    let open = state.handles.server().rules.call_audio == crate::license_gate::Mode::Agent;
    toggler(call_audio_now(state)).on_toggle_maybe(open.then_some(Message::ToggleCallAudio)).size(size).style(style::toggle).into()
}

/// `setting_row` when the license allows it, `locked_row` otherwise.
fn gated_row<'a>(
    state: &MainState,
    ok: bool,
    title: &'a str,
    desc: Option<&'a str>,
    on: bool,
    msg: impl Fn(bool) -> Message + 'a,
) -> Element<'a, Message> {
    if ok {
        setting_row(state, title, desc, on, msg)
    } else {
        locked_row(state, title)
    }
}

/// A setting the engine does not have yet: same look, dimmed, no handler.
fn disabled_setting_row<'a>(state: &MainState, title: &'a str, desc: &'a str, on: bool) -> Element<'a, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let row_el = row![
        column![text(title).size(15).color(t.muted), text(desc).size(13).color(t.muted)].spacing(4).width(Length::Fill),
        toggler(on).size(24).style(style::toggle),
    ]
    .spacing(16)
    .align_y(iced::Alignment::Center);
    tip(row_el.into(), "Not available yet", state.settings.theme_dark)
}

/// "Label  [select]" on one line.
fn select_row<'a>(state: &MainState, label: &'a str, control: Element<'a, Message>) -> Element<'a, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    row![text(label).size(14).color(t.muted_strong), control].spacing(14).align_y(iced::Alignment::Center).into()
}

fn disabled_select<'a>(state: &MainState, label: &'a str, value: &'a str) -> Element<'a, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let field = container(
        row![text(value).size(13).color(t.muted), glyph_icon(super::icons::CHEVRON_DOWN, 14.0, t.muted)]
            .spacing(24)
            .align_y(iced::Alignment::Center),
    )
    .padding([9, 12])
    .style(style::field);
    tip(select_row(state, label, field.into()), "Not adjustable yet", state.settings.theme_dark)
}

/// A device dropdown. With a saved choice that is listed, that device is shown. With nothing saved, the system default
/// device (`default_id`) is shown by its real name, as the engine is using it; `placeholder` appears only when neither
/// is in the list (a saved device that is unplugged, or the default is not one of `options`).
/// The microphone picker. The chosen microphone stays shown by its name while it is unplugged (or back under a new
/// id), instead of an empty box that read "Default microphone" although the default was never used.
pub(super) fn mic_select(state: &MainState) -> Element<'static, Message> {
    let options = crate::device_rules::only_virtual(&state.devices.capture, false);
    let selected = match (&state.settings.physical_mic_device_id, &state.settings.physical_mic_name) {
        (Some(id), name) => options
            .iter()
            .find(|d| &d.id == id)
            .or_else(|| name.as_ref().and_then(|n| options.iter().find(|d| &d.label == n)))
            .cloned()
            .or_else(|| Some(DeviceOption { id: id.clone(), label: name.clone().unwrap_or_else(|| "Chosen microphone".into()) })),
        (None, _) => state.devices.default_capture.as_deref().and_then(|id| options.iter().find(|d| d.id == id).cloned()),
    };
    pick_list(options, selected, Message::SelectPhysicalMic)
        .placeholder("Default microphone")
        .width(Length::Fill)
        .padding([9, 12])
        .text_size(13)
        .style(style::select)
        .into()
}

/// Under the picker while the chosen microphone is unplugged: ClearSpeak waits for it and never talks on another one.
fn mic_missing_hint(state: &MainState) -> Element<'static, Message> {
    let waiting = state.handles.counters.capture_waiting.load(std::sync::atomic::Ordering::Relaxed);
    if !waiting || state.settings.physical_mic_device_id.is_none() {
        return column![].into();
    }
    let t = style::tokens_for(state.settings.theme_dark);
    let name = state.settings.physical_mic_name.clone().unwrap_or_else(|| "The chosen microphone".into());
    text(format!(
        "{name} is not connected. ClearSpeak is waiting for it and uses it as soon as it is plugged in; it does not \
         switch to another microphone."
    ))
    .size(12)
    .color(t.danger)
    .into()
}

pub(super) fn device_select<'a>(
    options: Vec<DeviceOption>,
    selected_id: &Option<String>,
    default_id: Option<&str>,
    placeholder: &'a str,
    on: fn(DeviceOption) -> Message,
) -> Element<'a, Message> {
    let wanted = selected_id.as_deref().or(default_id);
    let selected = wanted.and_then(|id| options.iter().find(|d| d.id == id).cloned());
    pick_list(options, selected, on)
        .placeholder(placeholder)
        .width(Length::Fill)
        .padding([9, 12])
        .text_size(13)
        .style(style::select)
        .into()
}

fn icon_button<'a>(icon: &'static [u8], label: &'a str, msg: Message, st: fn(&iced::Theme, button::Status) -> button::Style, tint: Color) -> Element<'a, Message> {
    btn(row![glyph_icon(icon, 16.0, tint), text(label).size(13).font(bold())].spacing(8).align_y(iced::Alignment::Center))
        .padding([10, 16])
        .on_press(msg)
        .style(st)
        .into()
}

fn grid2<'a>(a: Element<'a, Message>, b: Element<'a, Message>, wide: bool) -> Element<'a, Message> {
    if wide {
        row![container(a).width(Length::FillPortion(1)), container(b).width(Length::FillPortion(1))].spacing(18).into()
    } else {
        column![a, b].spacing(18).into()
    }
}

/// Below this width the sidebar would squeeze the content, so the tabs move to the top.
const WIDE_MIN: f32 = 760.0;

/// Below this window width side-by-side cards and two-column rows stack, so nothing is squeezed or clipped.
const GRID_MIN: f32 = 960.0;

/// The full window. Wide: sidebar, top bar, page, status bar (like the product page). Narrow: the same pages under a
/// row of tabs, so it stays usable at any window size.
pub fn view_full(state: &MainState) -> Element<'_, Message> {
    iced::widget::responsive(move |size| {
        if size.width >= WIDE_MIN {
            wide_layout(state, size.width >= GRID_MIN, size.width, size.height)
        } else {
            narrow_layout(state, size.width)
        }
    })
    .into()
}

fn tab_body(state: &MainState, wide: bool, win_w: f32) -> Element<'_, Message> {
    match state.tab {
        Tab::Home => home_tab(state, wide, win_w),
        Tab::Phone => super::phone::phone_tab(state, wide),
        Tab::Microphone => microphone_tab(state, wide),
        Tab::CallAudio => call_audio_tab(state),
        Tab::Transcript => transcript_tab(state),
        Tab::Recording => recording_tab(state),
        Tab::CallForm => call_form_tab(state),
        Tab::Devices => devices_tab(state, wide),
        Tab::Advanced => advanced_tab(state, wide),
        Tab::Profile => profile_tab(state),
    }
}

/// (eyebrow, headline, intro) of each page - the same words as the product page.
fn page_text(tab: Tab) -> (&'static str, &'static str, &'static str) {
    match tab {
        Tab::Phone => ("PHONE", "Call from ClearSpeak.", "Dial, answer, hold, transfer and record, with your cleaned voice going straight into the call."),
        Tab::Home => ("AUDIO CONTROL CENTER", "Good audio starts here.", "Tune your voice and call experience before you join the conversation."),
        Tab::Microphone => ("MICROPHONE", "Shape what others hear.", "Clean up your voice before it reaches your meeting or call."),
        Tab::CallAudio => ("CALL AUDIO", "Make the caller easier to hear.", "Control incoming audio cleanup separately from your microphone."),
        Tab::Transcript => ("TRANSCRIPT", "Keep the conversation in view.", "Search and save a live transcript from your calls."),
        Tab::Recording => ("CALL RECORDING", "Every call, recorded on its own.", "Choose how ClearSpeak knows when each call starts and ends."),
        Tab::CallForm => ("CALL FORM", "The CRM form, filled as they talk.", "Name, phone and address appear as the caller says them. Check, correct and copy."),
        Tab::Devices => ("DEVICES", "Route your audio clearly.", "Choose which devices ClearSpeak should listen to and play through."),
        Tab::Advanced => ("ADVANCED", "Fine-tune your workspace.", "Choose the models, shortcuts, and system behavior that fit your setup."),
        Tab::Profile => ("PROFILE", "Who is using ClearSpeak.", "Your name and license. They stay on this PC."),
    }
}

/// The small second line under each sidebar entry.
fn nav_hint(tab: Tab) -> &'static str {
    match tab {
        Tab::Home => "Audio overview",
        Tab::Phone => "Softphone",
        Tab::Microphone => "Voice processing",
        Tab::CallAudio => "Incoming sound",
        Tab::Transcript => "Live captions",
        Tab::Recording => "Every call saved",
        Tab::CallForm => "Filled as they talk",
        Tab::Devices => "Audio routing",
        Tab::Advanced => "Fine-tune ClearSpeak",
        Tab::Profile => "Your account",
    }
}

fn nav_icon(tab: Tab) -> &'static [u8] {
    use super::icons;
    match tab {
        Tab::Home => icons::HOME,
        Tab::Phone => icons::PHONE,
        Tab::Microphone => icons::MIC,
        Tab::CallAudio => icons::PHONE,
        Tab::Transcript => icons::DOC,
        Tab::Recording => icons::PHONE,
        Tab::CallForm => icons::CLIPBOARD,
        Tab::Devices => icons::DEVICES,
        Tab::Advanced => icons::SLIDERS,
        Tab::Profile => icons::USER,
    }
}

/// The status chip (or button) at the right end of a page heading.
fn page_action(state: &MainState) -> Element<'_, Message> {
    let dark = state.settings.theme_dark;
    let t = style::tokens_for(dark);
    match state.tab {
        Tab::Home => status_dot_label("System ready", t.success, t.muted_strong),
        Tab::Phone => match state.phone.snap.reg {
            sip_phone::RegState::On => status_dot_label("Signed in", t.success, t.muted_strong),
            sip_phone::RegState::SigningIn => status_dot_label("Signing in\u{2026}", t.warning, t.muted_strong),
            sip_phone::RegState::Failed => status_dot_label("Not signed in", t.danger, t.muted_strong),
            sip_phone::RegState::Off => status_dot_label("Not signed in", t.line_strong, t.muted_strong),
        },
        Tab::Microphone => {
            let (label, kind) = match current_chip(state) {
                StatusChip::Muted => ("Microphone muted", ChipKind::Bad),
                StatusChip::Paused => ("Microphone paused", ChipKind::Off),
                _ => ("Microphone active", ChipKind::Ok),
            };
            chip(label, kind, dark)
        }
        Tab::CallAudio => {
            if speaker_ready(state) {
                chip("Running smoothly", ChipKind::Ok, dark)
            } else {
                chip("Not set up", ChipKind::Warn, dark)
            }
        }
        Tab::Transcript => {
            if crate::license_gate::locked_or(state.handles.server().rules.transcript, state.settings.transcript_on) {
                chip("Listening", ChipKind::Ok, dark)
            } else {
                chip("Off", ChipKind::Off, dark)
            }
        }
        Tab::Recording => match state.handles.recording() {
            Some(r) if r.paused => chip("On hold", ChipKind::Warn, dark),
            Some(_) => chip("Recording", ChipKind::Bad, dark),
            None if crate::license_gate::locked_or(state.handles.server().rules.record, state.settings.record_calls) => {
                chip("Waiting for a call", ChipKind::Ok, dark)
            }
            None => chip("Off", ChipKind::Off, dark),
        },
        Tab::CallForm => match &state.live_form {
            Some(lf) if lf.in_call => chip("On a call", ChipKind::Ok, dark),
            Some(_) => chip("Ready", ChipKind::Ok, dark),
            None => chip("Off", ChipKind::Off, dark),
        },
        Tab::Devices => icon_button(super::icons::REFRESH, "Refresh devices", Message::RefreshDevices, style::outline, t.muted_strong),
        Tab::Advanced => chip(if state.settings.profile.is_empty() { "Custom profile" } else { state.settings.profile.as_str() }, ChipKind::Off, dark),
        Tab::Profile => match license_status(state) {
            license::Status::Licensed(_) => chip("Licensed", ChipKind::Ok, dark),
            license::Status::Ended | license::Status::SignIn => chip("Not licensed", ChipKind::Bad, dark),
        },
    }
}

/// Where this copy stands: licensed, ended, or not signed in (refreshed on every Tick).
pub(super) fn license_status(state: &MainState) -> license::Status {
    state.license_status.clone()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// "Activate with code": shown when this build knows a license server. The admin makes a one-time code on the
/// server's Activate page; the PC gets its license by itself and then checks in every few hours.
fn activation_box(state: &MainState) -> Option<Element<'_, Message>> {
    if crate::online_license::server_url().is_empty() {
        return None;
    }
    let t = style::tokens_for(state.settings.theme_dark);
    let mut go = btn(text(if state.activating { "Activating..." } else { "Activate" }).size(13).font(bold())).padding([9, 18]).style(style::primary);
    if !state.activating && !state.activation_input.trim().is_empty() {
        go = go.on_press(Message::Activate);
    }
    Some(
        column![
            text("Activation code").size(13).color(t.muted),
            row![
                text_input("XXXX-XXXX-XXXX", &state.activation_input)
                    .on_input(Message::ActivationInput)
                    .on_submit(Message::Activate)
                    .padding([10, 12])
                    .size(15)
                    .font(iced::Font::MONOSPACE)
                    .width(Length::Fill),
                go,
            ]
            .spacing(10)
            .align_y(iced::Alignment::Center),
            text("Got a code from your admin? Type it here; this PC needs the internet for it.").size(12).color(t.muted),
        ]
        .spacing(6)
        .into(),
    )
}

/// "3 items", "1 item".
fn items(n: u32) -> String {
    if n == 1 { "1 item".into() } else { format!("{n} items") }
}

/// "5 min ago", "2 h ago", "just now".
fn ago(now: u64, then: u64) -> String {
    let s = now.saturating_sub(then);
    match s {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", s / 60),
        3600..=172_799 => format!("{} h ago", s / 3600),
        _ => format!("{} days ago", s / 86_400),
    }
}

/// The Admin Server connection in one line, and whether it is a problem (`None` without a server). Pure.
pub fn link_line(l: &crate::ipc::LinkWire, now: u64) -> Option<(String, bool)> {
    use crate::server_link::conn::{CONNECTED, UNREACHABLE};
    let waiting = if l.waiting == 0 { "nothing waiting to send".to_string() } else { format!("{} waiting to send", items(l.waiting)) };
    match l.state {
        CONNECTED => Some((format!("Admin Server: connected \u{00B7} {waiting}"), false)),
        UNREACHABLE => {
            let since = if l.last_ok == 0 { "since ClearSpeak started".to_string() } else { format!("last reached {}", ago(now, l.last_ok)) };
            let keep = if l.waiting == 0 {
                "New calls, recordings and logs are kept on this PC".to_string()
            } else {
                format!("{} kept on this PC", items(l.waiting))
            };
            Some((format!("Not connected to the Admin Server ({since}). {keep} and sent automatically when the connection is back."), true))
        }
        _ => None,
    }
}

/// Online state and the admin's notes, for the Profile page.
fn online_lines(state: &MainState) -> Option<Element<'_, Message>> {
    let t = style::tokens_for(state.settings.theme_dark);
    let link = link_line(&state.handles.server().link, now_secs());
    let line = crate::online_license::status_line(now_secs());
    if line.is_none() && link.is_none() {
        return None;
    }
    let mut col = column![].spacing(4);
    if let Some(line) = line {
        col = col.push(text(line).size(13).color(t.muted));
    }
    if let Some((l, bad)) = link {
        col = col.push(text(l).size(13).color(if bad { t.warning } else { t.muted }));
    }
    for n in crate::online_license::notices() {
        col = col.push(text(n).size(13).color(t.warning));
    }
    Some(col.into())
}

/// The full window shows the sign-in page instead of the app until this PC has a working license.
pub fn needs_sign_in(state: &MainState) -> bool {
    matches!(state.license_status, license::Status::SignIn | license::Status::Ended)
}

/// The sign-in page: this PC's Device Code (different on every PC, kept after sign-out) and a box for the license the
/// admin made for it.
pub fn view_sign_in(state: &MainState) -> Element<'_, Message> {
    let dark = state.settings.theme_dark;
    let page = column![logo_with_wordmark(dark, 34.0), sign_in_form(state, false)].spacing(18).max_width(600);
    scrollable(container(page).padding(32).width(Length::Fill).center_x(Length::Fill)).on_scroll(|_| Message::Scrolled).into()
}

/// Title, steps, Device Code with Copy, license box, Sign in and Import: the full sign-in page and, `small`, the card.
fn sign_in_form(state: &MainState, small: bool) -> Element<'_, Message> {
    let dark = state.settings.theme_dark;
    let t = style::tokens_for(dark);
    let status = license_status(state);
    let (title, lead) = if state.clock_wrong {
        ("Check this PC's clock", "The date on this PC is earlier than when ClearSpeak last ran. Correct the date and time, then try again.")
    } else if matches!(status, license::Status::SignIn) {
        (
            "Sign in to ClearSpeak",
            if small {
                "Send the Device Code to your admin, then paste the license they send you."
            } else {
                "1. Send the Device Code below to your admin.   2. They add you and choose your features.   3. Paste the license they send you here."
            },
        )
    } else {
        ("Sign in to continue", "Your license has ended or does not belong to this PC. Paste a current license from your admin to continue.")
    };
    let code = crate::device_id::code().unwrap_or_else(|| "Reading this PC...".to_string());
    let mut form = column![].spacing(12);
    if let Some(a) = activation_box(state) {
        form = form.push(a).push(text("Or, without a code:").size(12).color(t.muted));
    }
    let mut form = form.push(column![
        text("This PC's Device Code").size(13).color(t.muted),
        row![
            text(code).size(if small { 13 } else { 17 }).font(iced::Font::MONOSPACE).width(Length::Fill),
            btn(text("Copy").size(13)).padding([8, 16]).on_press(Message::CopyDeviceCode).style(style::outline),
        ]
        .spacing(10)
        .align_y(iced::Alignment::Center),
        text("It is different on every PC and stays the same if you sign out.").size(12).color(t.muted),
        text("License").size(13).color(t.muted),
        text_input("Paste your license here (CLNAI1...)", &state.license_input)
            .on_input(Message::LicenseInput)
            .on_submit(Message::ApplyLicense)
            .padding([10, 12])
            .size(14),
        row![
            btn(text("Sign in").size(14).font(bold())).padding([10, 22]).on_press(Message::ApplyLicense).style(style::primary),
            btn(text("Import .lic file").size(13)).padding([10, 18]).on_press(Message::ImportLicenseFile).style(style::outline),
        ]
        .spacing(10),
    ]
    .spacing(12));
    if let Some(note) = &state.license_note {
        form = form.push(text(note.clone()).size(13).color(t.warning));
    }
    let form: Element<'_, Message> =
        if small { container(form).padding(14).width(Length::Fill).style(style::card).into() } else { card(form) };
    column![text(title).size(if small { 18 } else { 26 }).font(bold()), text(lead).size(if small { 12 } else { 14 }).color(t.muted), form]
        .spacing(if small { 10 } else { 18 })
        .into()
}

/// The bar before sign-in: no switches yet, just a way to the sign-in card.
pub fn view_bar_sign_in(state: &MainState) -> Element<'_, Message> {
    let dark = state.settings.theme_dark;
    let t = style::tokens_for(dark);
    let bar = row![
        logo_with_wordmark(dark, 20.0),
        text("Not signed in").size(13).color(t.muted).width(Length::Fill),
        btn(text("Sign in").size(13).font(bold())).padding([7, 16]).on_press(Message::ShowSignInCard).style(style::primary),
    ]
    .spacing(12)
    .padding([8, 14])
    .align_y(iced::Alignment::Center);
    container(bar).width(Length::Fill).height(Length::Fill).center_y(Length::Fill).style(move |_| container::Style {
        background: Some(t.surface.into()),
        ..Default::default()
    })
    .into()
}

/// The Profile page: who you are (name, email, avatar) and the license.
fn profile_tab(state: &MainState) -> Element<'_, Message> {
    use super::icons;
    let dark = state.settings.theme_dark;
    let t = style::tokens_for(dark);
    let status = license_status(state);
    let (status_color, _) = match &status {
        license::Status::Licensed(_) => (t.success, ()),
        license::Status::Ended | license::Status::SignIn => (t.danger, ()),
    };

    let avatar_name = if let license::Status::Licensed(p) = &status { p.name.clone() } else { String::new() };
    let avatar = container(text(ui_logic::initials(&avatar_name)).size(26).font(bold()).color(Color::WHITE))
        .width(72)
        .height(72)
        .center_x(Length::Fixed(72.0))
        .center_y(Length::Fixed(72.0))
        .style(move |_| container::Style {
            background: Some(t.primary.into()),
            border: iced::Border { radius: 36.0.into(), ..Default::default() },
            ..Default::default()
        });
    // Name, email and organisation come from the license the admin issued; nothing here is typed by the user.
    let (shown_name, shown_email) = match &status {
        license::Status::Licensed(p) => {
            let mut second = p.email.clone();
            if !p.orgname.is_empty() {
                second = if second.is_empty() { p.orgname.clone() } else { format!("{second}  \u{00B7}  {}", p.orgname) };
            }
            (p.name.clone(), second)
        }
        _ => ("Not signed in".to_string(), "Your name and email appear here after you sign in.".to_string()),
    };
    let identity = row![
        avatar,
        column![text(shown_name).size(22).font(bold()), text(shown_email).size(13).color(t.muted), text(ui_logic::license_line(&status, now_secs())).size(13).color(status_color)]
            .spacing(4)
            .width(Length::Fill),
    ]
    .spacing(18)
    .align_y(iced::Alignment::Center);

    let mut licence = column![
        card_head(state, icons::SHIELD, style::Accent::Blue, "License", None, "Your admin issues a license for this PC. It works offline until it expires.", None),
        text(ui_logic::license_line(&status, now_secs())).size(14).color(status_color),
    ]
    .spacing(16);
    if let Some(o) = online_lines(state) {
        licence = licence.push(o);
    }
    if let Some(a) = activation_box(state) {
        licence = licence.push(a);
    }
    let mut licence = licence.push(column![
        column![
            text("This PC's Device Code").size(13).color(t.muted),
            row![
                text(crate::device_id::code().unwrap_or_else(|| "Reading this PC...".to_string())).size(15).font(iced::Font::MONOSPACE).width(Length::Fill),
                btn(text("Copy").size(13)).padding([7, 14]).on_press(Message::CopyDeviceCode).style(style::outline),
            ]
            .spacing(10)
            .align_y(iced::Alignment::Center),
            text("Send this code to your admin. The license they send back works only on this PC.").size(12).color(t.muted),
        ]
        .spacing(6),
        text_input("Paste your license here (CLNAI1.…)", &state.license_input).on_input(Message::LicenseInput).on_submit(Message::ApplyLicense).padding([10, 12]).size(14),
        row![
            btn(text("Apply").size(13).font(bold())).padding([9, 18]).on_press(Message::ApplyLicense).style(style::primary),
            btn(text("Import .lic file").size(13)).padding([9, 18]).on_press(Message::ImportLicenseFile).style(style::outline),
        ]
        .spacing(10),
    ]
    .spacing(16));
    if matches!(status, license::Status::Licensed(_)) {
        licence = licence.push(
            row![
                text("Signing out removes the license from this PC. Your admin can send it again.").size(12).color(t.muted).width(Length::Fill),
                {
                    // Two clicks: a stray click must not switch every feature off in the middle of a shift.
                    let armed = state.sign_out_armed.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(10));
                    btn(text(if armed { "Click again to sign out" } else { "Sign out" }).size(13))
                        .padding([9, 18])
                        .on_press(Message::AskSignOut)
                        .style(move |th, st| if armed { style::danger(th, st) } else { style::outline(th, st) })
                },
            ]
            .spacing(10)
            .align_y(iced::Alignment::Center),
        );
    }
    if let Some(note) = &state.license_note {
        licence = licence.push(text(note.clone()).size(13).color(t.muted));
    }

    column![card(identity), card(licence)].spacing(18).into()
}

/// A green (or amber) dot followed by a label.
fn status_dot_label<'a>(label: &'a str, dot: Color, ink: Color) -> Element<'a, Message> {
    row![text("\u{25CF}").size(11).color(dot), text(label).size(13).color(ink)].spacing(7).align_y(iced::Alignment::Center).into()
}

/// The bar above every page: call-audio state at the left; profile and "collapse to bar" at the right.
fn top_bar(state: &MainState) -> Element<'_, Message> {
    let dark = state.settings.theme_dark;
    let t = style::tokens_for(dark);
    let left = if !call_audio_now(state) {
        chip("Call audio off", ChipKind::Off, dark)
    } else if speaker_ready(state) {
        chip("Call audio ready", ChipKind::Ok, dark)
    } else {
        chip("Call audio not set up", ChipKind::Warn, dark)
    };
    let selected_profile = ui_logic::active_profile(&state.settings.profile, &mic_snapshot(state));
    let bar = row![
        left,
        container(text("")).width(Length::Fill),
        glyph_icon(super::icons::USER, 16.0, t.muted),
        text(selected_profile.unwrap_or("Custom")).size(13).color(t.muted_strong),
        pick_list(&ui_logic::PROFILE_NAMES[..], selected_profile, Message::SelectProfile)
            .placeholder("Custom")
            .width(Length::Fixed(112.0))
            .padding([9, 12])
            .text_size(13)
            .style(style::select),
        btn(container(glyph_icon(super::icons::EXPAND, 16.0, t.muted_strong)).center_x(Length::Fill).center_y(Length::Fill))
            .width(36)
            .height(36)
            .padding(0)
            .on_press(Message::ToggleCompact)
            .style(style::outline),
    ]
    .spacing(10)
    .align_y(iced::Alignment::Center);
    column![
        container(bar).padding([0, 34]).width(Length::Fill).height(70).align_y(iced::alignment::Vertical::Center).style(style::surface),
        hrule(),
    ]
    .into()
}

/// The strip under every page: CPU, audio delay, health and the mute hotkey.
fn status_bar(state: &MainState) -> Element<'_, Message> {
    let dark = state.settings.theme_dark;
    let t = style::tokens_for(dark);
    let cpu = state.cpu_percent.map_or("--".to_string(), |p| format!("{p:.0}%"));
    let delay = if state.settings.accent_on {
        let ms = state.handles.accent.status().latency_ms;
        if ms > 0.0 { format!("~{:.1} s", ms / 1000.0) } else { "~0.5 s".to_string() }
    } else {
        "<20 ms".to_string()
    };
    let (health, health_color) = if !state.alerts.is_empty() {
        ("Needs attention", t.warning)
    } else {
        match state.status {
            RealtimeStatus::Overloaded => ("Overloaded", t.danger),
            RealtimeStatus::Degraded => ("Degraded", t.warning),
            _ => ("System healthy", t.success),
        }
    };
    let small = |s: String| text(s).size(11).color(t.muted);
    let strong = |s: String| text(s).size(11).color(t.muted_strong).font(bold());
    let bar = row![
        small("CPU".into()),
        strong(cpu),
        vrule(14.0),
        small("Audio delay".into()),
        strong(delay),
        container(text("")).width(Length::Fill),
        glyph_icon(super::icons::PULSE, 14.0, health_color),
        small(health.into()),
        vrule(14.0),
        strong("Ctrl + Shift + M".into()),
    ]
    .spacing(10)
    .align_y(iced::Alignment::Center);
    column![hrule(), container(bar).padding([0, 34]).width(Length::Fill).height(48).align_y(iced::alignment::Vertical::Center).style(style::surface)].into()
}

fn sidebar_row<'a>(icon: &'static [u8], label: &'a str, right: Option<String>, msg: Message, t: style::Tokens) -> Element<'a, Message> {
    let mut r = row![glyph_icon(icon, 17.0, t.muted_strong), text(label).size(13), container(text("")).width(Length::Fill)]
        .spacing(12)
        .align_y(iced::Alignment::Center);
    if let Some(s) = right {
        r = r.push(text(s).size(11).color(t.muted));
    }
    btn(r).width(Length::Fill).padding([9, 10]).on_press(msg).style(style::nav_item(false)).into()
}

/// Below this window height the sidebar entries drop their second line, so all of them fit without scrolling (with
/// both lines only the first four showed at the usual window size, hiding Call recording, Devices and Advanced).
const NAV_FULL_MIN_H: f32 = 1000.0;

fn wide_layout(state: &MainState, grid: bool, win_w: f32, win_h: f32) -> Element<'_, Message> {
    use super::icons;
    let dark = state.settings.theme_dark;
    let t = style::tokens_for(dark);
    let selected_profile = ui_logic::active_profile(&state.settings.profile, &mic_snapshot(state));
    let profile_name = selected_profile.unwrap_or("Custom");

    // Workspace card = the profile picker.
    let initial = profile_name.chars().next().unwrap_or('C').to_uppercase().to_string();
    let avatar = container(text(initial).size(13).color(Color::WHITE).font(bold()))
        .width(28)
        .height(28)
        .center_x(Length::Fixed(28.0))
        .center_y(Length::Fixed(28.0))
        .style(move |_| container::Style {
            background: Some(Color::from_rgb8(0x15, 0x2E, 0x64).into()),
            border: iced::Border { radius: 8.0.into(), ..Default::default() },
            ..Default::default()
        });
    let workspace = container(
        row![
            avatar,
            column![
                pick_list(&ui_logic::PROFILE_NAMES[..], selected_profile, Message::SelectProfile)
                    .placeholder("Custom")
                    .width(Length::Fill)
                    .padding(0)
                    .text_size(13)
                    .font(bold())
                    .style(style::select_bare),
                text("Workspace").size(11).color(t.muted),
            ]
            .spacing(1)
            .width(Length::Fill),
        ]
        .spacing(10)
        .align_y(iced::Alignment::Center),
    )
    .padding([10, 12])
    .width(Length::Fill)
    .style(style::card);

    let roomy = win_h >= NAV_FULL_MIN_H;
    let mut nav = column![].spacing(if roomy { 4 } else { 2 });
    for tab in Tab::ALL {
        let current = tab == state.tab;
        let ink = if current { t.primary } else { t.muted_strong };
        let label: Element<'_, Message> = if roomy {
            column![text(tab.label()).size(14).font(bold()), text(nav_hint(tab)).size(11).color(if current { t.primary } else { t.muted })]
                .spacing(2)
                .into()
        } else {
            text(tab.label()).size(14).font(bold()).into()
        };
        let mut entry = row![glyph_icon(nav_icon(tab), if roomy { 19.0 } else { 17.0 }, ink), label, container(text("")).width(Length::Fill)]
            .spacing(13)
            .align_y(iced::Alignment::Center);
        if current {
            entry = entry.push(glyph_icon(icons::CHEVRON_RIGHT, 15.0, t.primary));
        }
        let pad = if roomy { [10, 12] } else { [7, 12] };
        nav = nav.push(btn(entry).width(Length::Fill).padding(pad).on_press(Message::SelectTab(tab)).style(style::nav_item(current)));
    }

    let theme_row = sidebar_row(
        if dark { icons::SUN } else { icons::MOON },
        if dark { "Light mode" } else { "Dark mode" },
        Some(if dark { "On" } else { "Off" }.to_string()),
        Message::ToggleDarkTheme(!dark),
        t,
    );
    let profile_row = btn(
        row![
            container(text(ui_logic::initials(&state.settings.user_name)).size(14).font(bold()).color(t.primary))
                .width(36)
                .height(36)
                .center_x(Length::Fixed(36.0))
                .center_y(Length::Fixed(36.0))
                .style(move |_| container::Style {
                    background: Some(t.primary_soft.into()),
                    border: iced::Border { radius: 18.0.into(), ..Default::default() },
                    ..Default::default()
                }),
            column![
                text(if state.settings.user_name.trim().is_empty() { "Not signed in".to_string() } else { state.settings.user_name.clone() }).size(16).font(bold()),
                text(ui_logic::license_line(&license_status(state), now_secs())).size(11).color(t.muted),
            ]
            .spacing(1),
            container(text("")).width(Length::Fill),
            glyph_icon(icons::CHEVRON_RIGHT, 15.0, t.muted),
        ]
        .spacing(12)
        .align_y(iced::Alignment::Center),
    )
    .width(Length::Fill)
    .padding([8, 10])
    .on_press(Message::SelectTab(Tab::Profile))
    .style(style::nav_item(false));

    let top = column![
        container(logo_with_wordmark(dark, 34.0)).padding([6, 8]),
        workspace,
        container(text("WORKSPACE").size(11).color(t.muted).font(bold())).padding([10, 12]),
        nav,
    ]
    .spacing(8);
    let bottom = column![
        hrule(),
        sidebar_row(icons::HELP, "Help center", None, Message::OpenInstallGuide, t),
        theme_row,
        hrule(),
        profile_row,
    ]
    .spacing(6);
    // Short windows: the navigation scrolls, Help center / Dark mode / Profile never leave the screen.
    let sidebar = container(column![scrollable(top).height(Length::Fill).on_scroll(|_| Message::Scrolled), bottom].spacing(8))
        .padding([16, 14])
        .width(Length::Fixed(254.0))
        .height(Length::Fill)
        .style(style::sidebar);

    let (eyebrow, title, intro) = page_text(state.tab);
    let header = row![
        column![text(eyebrow).size(11).color(t.muted_strong).font(bold()), text(title).size(36), text(intro).size(14).color(t.muted)]
            .spacing(8)
            .width(Length::Fill),
        container(page_action(state)).align_y(iced::alignment::Vertical::Bottom).height(Length::Fixed(88.0)),
    ]
    .spacing(12)
    .align_y(iced::Alignment::End);

    let page = column![header, alert_banner(state), tab_body(state, grid, win_w), warning_banner(state)].spacing(22).padding([30, 30]);
    row![
        sidebar,
        column![top_bar(state), scrollable(page).width(Length::Fill).height(Length::Fill).on_scroll(|_| Message::Scrolled), status_bar(state)].width(Length::Fill).height(Length::Fill),
    ]
    .into()
}

/// The engine's start-up warnings as the page's amber banner: bold title, details, and (for call-audio setup) a chevron to
/// the Devices page. Warnings read "Title - details".
fn warning_banner(state: &MainState) -> Element<'_, Message> {
    let dark = state.settings.theme_dark;
    let t = style::tokens_for(dark);
    let ink = amber_text(dark);
    let mut col = column![].spacing(10);
    for w in &state.warnings {
        let (title, rest) = ui_logic::split_warning(w);
        let mark = container(text("!").size(12).color(Color::WHITE).font(bold()))
            .width(20)
            .height(20)
            .center_x(Length::Fixed(20.0))
            .center_y(Length::Fixed(20.0))
            .style(move |_| container::Style {
                background: Some(t.warning.into()),
                border: iced::Border { radius: 10.0.into(), ..Default::default() },
                ..Default::default()
            });
        let mut body = column![].spacing(3).width(Length::Fill);
        if let Some(title) = title {
            body = body.push(text(title.to_string()).size(14).color(ink).font(bold()));
        }
        body = body.push(text(rest).size(14).color(ink));
        let mut line = row![mark, body].spacing(12).align_y(iced::Alignment::Start);
        if w.contains("speaker-source") || w.contains("virtual") {
            line = line.push(
                btn(glyph_icon(super::icons::CHEVRON_RIGHT, 16.0, t.muted))
                    .padding([2, 8])
                    .on_press(Message::SelectTab(Tab::Devices))
                    .style(style::text_button),
            );
        }
        col = col.push(container(line).padding([4, 4]).width(Length::Fill));
    }
    col.into()
}

fn narrow_layout(state: &MainState, win_w: f32) -> Element<'_, Message> {
    let dark = state.settings.theme_dark;
    let chip_now = current_chip(state);
    let selected_profile = ui_logic::active_profile(&state.settings.profile, &mic_snapshot(state));
    let header = row![
        logo_with_wordmark(dark, 30.0),
        chip(chip_now.label(), chip_kind(chip_now), dark),
        container(text("")).width(Length::Fill),
        text("Profile").size(12),
        pick_list(&ui_logic::PROFILE_NAMES[..], selected_profile, Message::SelectProfile).placeholder("Custom"),
        btn(container(glyph_icon(super::icons::EXPAND, 16.0, style::tokens_for(dark).muted_strong)).center_x(Length::Fill).center_y(Length::Fill))
            .width(34)
            .height(34)
            .padding(0)
            .on_press(Message::ToggleCompact)
            .style(style::outline),
    ]
    .spacing(10)
    .align_y(iced::Alignment::Center)
    .padding([14, 18]);

    let mut tab_bar = row![].spacing(2);
    for t in Tab::ALL {
        let current = t == state.tab;
        tab_bar = tab_bar.push(
            btn(text(t.label()).size(13))
                .padding([8, 10])
                .on_press(Message::SelectTab(t))
                .style(move |th, s| if current { style::primary(th, s) } else { style::text_button(th, s) }),
        );
    }

    let body = tab_body(state, false, win_w);

    column![
        header,
        alert_banner(state),
        // Sideways scrolling: on a narrow window the seven tabs never get cut off.
        container(scrollable(tab_bar).direction(iced::widget::scrollable::Direction::Horizontal(iced::widget::scrollable::Scrollbar::new().width(3).scroller_width(3))).on_scroll(|_| Message::Scrolled))
            .padding([0, 12]),
        iced::widget::rule::horizontal(1),
        scrollable(column![body, warning_banner(state)].spacing(18).padding(18)).height(Length::Fill).on_scroll(|_| Message::Scrolled),
    ]
    .into()
}

/// The current problems (nothing when there are none), shown on every tab: errors in a red banner (something does
/// not work), warnings in a yellow one (something to fix when you can). Each says what to do; each is also in the log.
fn alert_banner(state: &MainState) -> Element<'_, Message> {
    let server = server_banner(state);
    if state.alerts.is_empty() {
        return server;
    }
    let mut out = column![].spacing(8);
    for warn in [false, true] {
        let mut col = column![].spacing(4);
        let mut any = false;
        for a in state.alerts.iter().filter(|a| a.warn == warn) {
            col = col.push(text(format!("{} {}", if warn { "\u{25B2}" } else { "\u{26A0}" }, a.text)).size(13));
            any = true;
        }
        if any {
            let c = container(col).padding(10).width(Length::Fill);
            out = out.push(if warn { c.style(warning_box) } else { c.style(container::danger) });
        }
    }
    out.push(server).into()
}

/// Yellow box for warnings (the theme's warning colour and its matching text colour).
fn warning_box(theme: &iced::Theme) -> container::Style {
    let p = theme.extended_palette();
    container::Style {
        background: Some(p.warning.base.color.into()),
        text_color: Some(p.warning.base.text),
        border: iced::border::rounded(6),
        ..container::Style::default()
    }
}

/// The Admin Server's notes: its messages (until dismissed), "Supervisor listening" and an update to install.
/// Nothing without a server.
fn server_banner(state: &MainState) -> Element<'_, Message> {
    let sv = state.handles.server();
    let mut col = column![].spacing(6);
    // Only once a heartbeat has failed: the link says so itself, nothing to guess.
    if let Some((line, true)) = link_line(&sv.link, now_secs()) {
        col = col.push(container(text(format!("\u{26A0} {line}")).size(13)).padding(10).width(Length::Fill).style(container::rounded_box));
    }
    let fresh: Vec<(u32, String)> = sv.messages.iter().filter(|(n, _)| *n > state.admin_dismissed).cloned().collect();
    if let Some(last) = fresh.last().map(|(n, _)| *n) {
        let mut msgs = column![].spacing(2).width(Length::Fill);
        for (_, m) in fresh {
            msgs = msgs.push(text(format!("From your admin: {m}")).size(13));
        }
        let dismiss = btn(text("Dismiss").size(12)).padding([4, 10]).style(style::outline).on_press(Message::DismissAdminMessage(last));
        col = col.push(
            container(row![msgs, dismiss].spacing(10).align_y(iced::Alignment::Center))
                .padding(10)
                .width(Length::Fill)
                .style(container::rounded_box),
        );
    }
    if sv.preshift_due {
        let go = btn(text("Pre-shift check").size(12)).padding([4, 10]).style(style::primary).on_press(Message::OpenVoiceTest);
        col = col.push(
            container(
                row![text("Your admin asks for a pre-shift check today. Run it before your first call.").size(13).width(Length::Fill), go]
                    .spacing(10)
                    .align_y(iced::Alignment::Center),
            )
            .padding(10)
            .width(Length::Fill)
            .style(container::rounded_box),
        );
    }
    if sv.listening {
        col = col.push(container(text("\u{25CF} Supervisor listening").size(13)).padding(10).width(Length::Fill).style(container::rounded_box));
    }
    if let Some(u) = sv.update {
        let mut line = column![text(format!("Update available: ClearSpeak {}", u.version)).size(13)].spacing(2).width(Length::Fill);
        if !u.notes.trim().is_empty() {
            line = line.push(text(u.notes.trim().to_string()).size(12));
        }
        let go = btn(text("Update now").size(12)).padding([4, 10]).style(style::primary).on_press(Message::UpdateNow);
        col = col.push(
            container(row![line, go].spacing(10).align_y(iced::Alignment::Center)).padding(10).width(Length::Fill).style(container::rounded_box),
        );
    }
    col.into()
}


/// A hover name for a control in the collapsed bar.
fn tip<'a>(content: Element<'a, Message>, label: impl Into<String>, dark: bool) -> Element<'a, Message> {
    let bg = if dark { Color::from_rgb8(0x0B, 0x0E, 0x14) } else { Color::from_rgb8(0x1F, 0x25, 0x33) };
    iced::widget::tooltip(
        content,
        container(text(label.into()).size(12).color(Color::WHITE)).padding([4, 8]).style(move |_| container::Style {
            background: Some(bg.into()),
            border: iced::Border { radius: 6.0.into(), ..Default::default() },
            ..Default::default()
        }),
        iced::widget::tooltip::Position::Top,
    )
    .gap(4)
    .into()
}

/// Height of the see-through strip above the collapsed bar, where hover names are drawn (a window can only draw
/// inside itself). `gui::COMPACT_WINDOW_SIZE` includes it.
pub const TIP_STRIP: f32 = 28.0;

/// The collapsed bar (a Krisp-style horizontal pill): logo, microphone and call-audio status with the level meter, four
/// quick switches (Noise, Voices, Accent, Transcript), Mute, Settings and Expand. Undecorated and draggable; Expand opens
/// the full window in the middle of the screen.
pub fn view_bar(state: &MainState) -> Element<'_, Message> {
    use super::icons;
    let dark = state.settings.theme_dark;
    let h = &state.handles;
    let tk = style::tokens_for(dark);
    let (ink, blue, blue_wash, green, orange) = (tk.text, tk.primary, tk.primary_soft, tk.success, tk.warning);
    let (panel_bg, line, button_bg) = (tk.surface, tk.line, tk.soft);

    fn glyph<'a>(bytes: &'static [u8], size: f32, color: Color) -> Element<'a, Message> {
        svg(svg::Handle::from_memory(bytes))
            .width(size)
            .height(size)
            .style(move |_, _| svg::Style { color: Some(color) })
            .into()
    }

    // An icon with a small status dot at its lower right.
    let with_dot = |bytes: &'static [u8], dot: Color| -> Element<'_, Message> {
        let badge = container(text("")).width(8).height(8).style(move |_| container::Style {
            background: Some(dot.into()),
            border: iced::Border { color: panel_bg, width: 1.5, radius: 6.0.into() },
            ..Default::default()
        });
        iced::widget::stack![
            container(glyph(bytes, 17.0, ink)).padding([0, 2]),
            container(badge).width(Length::Fill).height(Length::Fill).align_x(iced::alignment::Horizontal::Right).align_y(iced::alignment::Vertical::Bottom),
        ]
        .width(22)
        .height(22)
        .into()
    };

    // A square icon switch: highlighted with a blue outline while on.
    let switch = |bytes: &'static [u8], on: bool, msg: Message| -> Element<'_, Message> {
        btn(container(glyph(bytes, 16.0, if on { blue } else { ink })).center_x(Length::Fill).center_y(Length::Fill))
            .width(32)
            .height(32)
            .padding(0)
            .on_press(msg)
            .style(move |_, status| {
                let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
                button::Style {
                    background: if on {
                        Some(blue_wash.into())
                    } else if hovered {
                        Some(button_bg.into())
                    } else {
                        None
                    },
                    border: iced::Border { color: if on { blue } else { Color::TRANSPARENT }, width: 1.5, radius: 9.0.into() },
                    ..Default::default()
                }
            })
            .into()
    };

    let plain = |bytes: &'static [u8], msg: Message| -> Element<'_, Message> {
        btn(container(glyph(bytes, 16.0, ink)).center_x(Length::Fill).center_y(Length::Fill))
            .width(28)
            .height(28)
            .padding(0)
            .on_press(msg)
            .style(move |_, status| button::Style {
                background: matches!(status, button::Status::Hovered | button::Status::Pressed).then(|| button_bg.into()),
                border: iced::Border { radius: 10.0.into(), ..Default::default() },
                ..Default::default()
            })
            .into()
    };

    let muted = !h.mic_master_enabled.is_on();
    let mic_dot = match current_chip(state) {
        StatusChip::Muted => red(),
        StatusChip::Paused => grey(),
        _ => green,
    };
    let speaker_dot = if speaker_ready(state) {
        green
    } else if !call_audio_now(state) {
        tk.muted
    } else {
        orange
    };
    let divider = || container(text("")).width(1).height(22).style(move |_| container::Style { background: Some(line.into()), ..Default::default() });

    let mute = btn(
        row![glyph(icons::MIC, 14.0, if muted { red() } else { ink }), text(if muted { "Unmute" } else { "Mute" }).size(12).color(if muted { red() } else { ink })]
            .spacing(5)
            .align_y(iced::Alignment::Center),
    )
    .padding([6, 11])
    .on_press(Message::ToggleMute)
    .style(move |_, status| button::Style {
        background: Some(if matches!(status, button::Status::Hovered | button::Status::Pressed) { line } else { button_bg }.into()),
        border: iced::Border { radius: 10.0.into(), ..Default::default() },
        ..Default::default()
    });

    let bar = row![
        tip(logo_mark(dark, 24.0), "ClearSpeak", dark),
        divider(),
        tip(with_dot(icons::MIC, mic_dot), format!("Microphone: {}", current_chip(state).label()), dark),
        tip(
            progress_bar(0.0..=1.0, state.level.clamp(0.0, 1.0)).length(Length::Fixed(48.0)).girth(Length::Fixed(5.0)).into(),
            "Microphone level",
            dark,
        ),
        tip(
            with_dot(icons::SPEAKER, speaker_dot),
            if speaker_ready(state) {
                "Call audio: ready"
            } else if !call_audio_now(state) {
                "Call audio: off"
            } else {
                "Call audio: needs a second virtual cable"
            },
            dark,
        ),
        divider(),
        if allowed(state).nc {
            tip(switch(icons::WAVE, h.mic_noise.is_on(), Message::ToggleMicNoise(!h.mic_noise.is_on())), "Noise removal", dark)
        } else {
            tip(switch(icons::WAVE, false, Message::OpenFullAt(Tab::Profile)), format!("Noise removal: {}", locked_reason(state)), dark)
        },
        if allowed(state).bvc {
            tip(switch(icons::PEOPLE, h.mic_bvc.is_on(), Message::ToggleMicBvc(!h.mic_bvc.is_on())), "Background voices", dark)
        } else {
            tip(switch(icons::PEOPLE, false, Message::OpenFullAt(Tab::Profile)), format!("Background voices: {}", locked_reason(state)), dark)
        },
        if allowed(state).accent {
            tip(switch(icons::TRANSLATE, state.settings.accent_on, Message::ToggleAccent(!state.settings.accent_on)), "Accent conversion", dark)
        } else {
            tip(switch(icons::TRANSLATE, false, Message::OpenFullAt(Tab::Profile)), format!("Accent conversion: {}", locked_reason(state)), dark)
        },
        tip(mute.into(), "Mute or unmute the microphone (Ctrl+Shift+M)", dark),
        tip(plain(icons::EXPAND, Message::ToggleCompact), "Open the full window", dark),
        tip(plain(icons::CLOSE, Message::WindowClosed), "Close (ClearSpeak keeps running in the tray)", dark),
    ]
    .spacing(4)
    .align_y(iced::Alignment::Center);

    // An alert (accent paused, engine lost...) shows as a thin line under the controls.
    // The bar is one row high, so a problem (accent paused, engine lost...) shows as a red "!" at its right end; the
    // full window has the details. Yellow when every problem is only a warning.
    let alert_dot = if state.alerts.iter().all(|a| a.warn) { Color::from_rgb8(0xD9, 0x9A, 0x1E) } else { red() };
    let inner = if state.alerts.is_empty() {
        bar
    } else {
        bar.push(
            container(text("!").size(13).color(Color::WHITE))
                .width(20)
                .height(20)
                .center_x(Length::Fixed(20.0))
                .center_y(Length::Fixed(20.0))
                .style(move |_| container::Style {
                    background: Some(alert_dot.into()),
                    border: iced::Border { radius: 10.0.into(), ..Default::default() },
                    ..Default::default()
                }),
        )
    };

    let pill = container(inner).padding([6, 11]).style(move |_| container::Style {
        background: Some(panel_bg.into()),
        border: iced::Border { color: line, width: 1.0, radius: 15.0.into() },
        shadow: iced::Shadow::default(), // no shadows: see `style::NO_SHADOWS`
        ..Default::default()
    });
    // Press anywhere that is not a control to drag the (undecorated) window.
    iced::widget::mouse_area(column![container(text("")).height(Length::Fixed(TIP_STRIP)), container(pill).padding(4)])
        .on_press(Message::DragWindow)
        .into()
}

/// The card shown when the program is clicked: your voice (level, device, Cancel noise, accent), the live transcript, a
/// Refresh that puts the devices back to the defaults, and a big Mute button. Problems show right under the header.
/// The gear opens the full window, after the settings password. Undecorated and draggable; Escape or the X hides it (ClearSpeak keeps running in the tray).
/// The card's "Calls" section: the recording state, and the Record and Live transcript switches (greyed out with a
/// note when the Admin Server locks them).
fn calls_card_section(state: &MainState) -> Element<'static, Message> {
    use crate::license_gate::{locked_or, Mode};
    let dark = state.settings.theme_dark;
    let t = style::tokens_for(dark);
    let rules = state.handles.server().rules;
    let record_now = locked_or(rules.record, state.settings.record_calls);
    let transcript_now = locked_or(rules.transcript, state.settings.transcript_on);
    let (state_line, color) = match state.handles.recording() {
        Some(r) if r.paused => (format!("On hold \u{00B7} {}", r.app), t.warning),
        Some(r) => (format!("Recording {} \u{00B7} {}:{:02}", r.app, r.secs / 60, r.secs % 60), t.danger),
        None if record_now => ("Waiting for a call".to_string(), t.success),
        None => ("Not recording calls".to_string(), t.muted),
    };
    let switch = move |title: &'static str, desc: &'static str, on: bool, mode: Mode, msg: fn(bool) -> Message| -> Element<'static, Message> {
        let desc = match mode {
            Mode::Agent => desc,
            Mode::On => "Kept on by your admin",
            Mode::Off => "Switched off by your admin",
        };
        row![
            column![text(title).size(15), text(desc).size(12).color(t.muted)].spacing(3).width(Length::Fill),
            toggler(on).on_toggle_maybe((mode == Mode::Agent).then_some(msg)).size(24).style(style::toggle),
        ]
        .spacing(12)
        .align_y(iced::Alignment::Center)
        .into()
    };
    column![
        row![
            text("Calls").size(16).font(bold()),
            container(text("")).width(Length::Fill),
            text("\u{25CF}").size(11).color(color),
            text(state_line).size(13).color(color),
        ]
        .spacing(8)
        .align_y(iced::Alignment::Center),
        switch("Record calls", "Audio and transcript of each call", record_now, rules.record, Message::ToggleRecordCalls),
        switch("Live transcript", "Your words on screen as you speak", transcript_now, rules.transcript, Message::ToggleTranscript),
    ]
    .spacing(12)
    .into()
}

pub fn view_card(state: &MainState) -> Element<'_, Message> {
    use super::icons;
    let dark = state.settings.theme_dark;
    let h = &state.handles;
    let t = style::tokens_for(dark);
    let (ink, panel_bg, line, button_bg) = (t.text, t.surface, t.line, t.soft);

    let icon_btn = |bytes: &'static [u8], msg: Message| -> Element<'_, Message> {
        btn(container(glyph_icon(bytes, 17.0, ink)).center_x(Length::Fill).center_y(Length::Fill))
            .width(30)
            .height(30)
            .padding(0)
            .on_press(msg)
            .style(move |_, status| button::Style {
                background: matches!(status, button::Status::Hovered | button::Status::Pressed).then(|| button_bg.into()),
                border: iced::Border { radius: 10.0.into(), ..Default::default() },
                ..Default::default()
            })
            .into()
    };
    let section = |content: Element<'static, Message>| -> Element<'static, Message> {
        container(content).padding(14).width(Length::Fill).style(style::card).into()
    };
    // Title and a coloured one-line description at the left, a pill switch at the right.
    let switch_row = |title: &'static str, desc: String, desc_color: Color, on: bool, msg: fn(bool) -> Message| -> Element<'static, Message> {
        row![
            column![text(title).size(15), text(desc).size(12).color(desc_color)].spacing(3).width(Length::Fill),
            toggler(on).on_toggle(msg).size(24).style(style::toggle),
        ]
        .spacing(12)
        .align_y(iced::Alignment::Center)
        .into()
    };

    let status = current_chip(state);
    let header = row![
        logo_with_wordmark(dark, 24.0),
        chip(status.label(), chip_kind(status), dark),
        container(text("")).width(Length::Fill),
        icon_btn(icons::PHONE, Message::Phone(super::phone::PhoneMsg::ToggleView)),
        icon_btn(icons::GEAR, Message::OpenFullAt(Tab::Advanced)),
        icon_btn(icons::CLOSE, Message::WindowClosed),
    ]
    .spacing(10)
    .align_y(iced::Alignment::Center);

    let body: Element<'_, Message> = match &state.password {
        Some(p) => password_box(state, p),
        // Before a license, the card is the sign-in screen (Device Code, paste, Sign in).
        None if needs_sign_in(state) => sign_in_form(state, true),
        None if state.voice_test.open => container(voice_test_panel(state, true)).padding(14).width(Length::Fill).style(style::card).into(),
        None => {
            // "Cancel noise" is one switch for everything that cleans the mic: noise, background voices and echo.
            let cancel_on = h.mic_noise.is_on() || h.mic_bvc.is_on() || h.echo_cancel.is_on();

            // What the accent stage is really doing: grey line when off, then green converting, amber starting, red problem.
            let accent = h.accent.status();
            let (accent_desc, accent_color) = if !state.settings.accent_on {
                ("Indian \u{2192} American \u{00B7} keeps your own voice \u{00B7} adds ~0.3 s delay".to_string(), amber_text(dark))
            } else {
                let color = match accent.state {
                    accent_onnx::pipeline::AccentState::Active => t.success,
                    accent_onnx::pipeline::AccentState::Loading | accent_onnx::pipeline::AccentState::Starting => t.warning,
                    accent_onnx::pipeline::AccentState::Paused | accent_onnx::pipeline::AccentState::Unavailable => t.danger,
                    accent_onnx::pipeline::AccentState::Off => t.muted,
                };
                (accent.line(), color)
            };

            let selected_profile = ui_logic::active_profile(&state.settings.profile, &mic_snapshot(state));
            let profile_row = row![
                glyph_icon(icons::USER, 15.0, t.muted),
                text("Profile").size(13).color(t.muted),
                container(text("")).width(Length::Fill),
                pick_list(&ui_logic::PROFILE_NAMES[..], selected_profile, Message::SelectProfile)
                    .placeholder("Custom")
                    .width(Length::Fixed(170.0))
                    .padding([7, 10])
                    .text_size(13)
                    .style(style::select),
            ]
            .spacing(8)
            .align_y(iced::Alignment::Center);

            let voice = section(
                column![
                    row![
                        glyph_icon(icons::MIC, 17.0, t.primary),
                        text("Your voice").size(16).font(bold()),
                        container(text("")).width(Length::Fill),
                        progress_bar(0.0..=1.0, state.level.clamp(0.0, 1.0)).length(Length::Fixed(110.0)).girth(Length::Fixed(6.0)).style(style::meter),
                    ]
                    .spacing(10)
                    .align_y(iced::Alignment::Center),
                    mic_select(state),
                    mic_missing_hint(state),
                    bluetooth_hint(state),
                    if allowed(state).nc || allowed(state).bvc {
                        switch_row(
                            "Cancel noise",
                            "Background noise and voices on your microphone".to_string(),
                            t.muted,
                            cancel_on,
                            Message::ToggleCancelNoise,
                        )
                    } else {
                        locked_row(state, "Cancel noise")
                    },
                    row![
                        text("Noise reduction").size(13).color(t.muted),
                        container(text("")).width(Length::Fill),
                        pick_list(&ui_logic::NR_STRENGTH_NAMES[..], Some(ui_logic::nr_strength_name(h.mic_nr_strength.load())), Message::SelectNrStrength)
                            .width(Length::Fixed(120.0))
                            .padding([6, 10])
                            .text_size(13)
                            .style(style::select),
                    ]
                    .spacing(10)
                    .align_y(iced::Alignment::Center),
                    mic_boost_control(state, 13.0),
                    if allowed(state).accent {
                        switch_row("Convert my accent", accent_desc, accent_color, state.settings.accent_on, Message::ToggleAccent)
                    } else {
                        locked_row(state, "Convert my accent")
                    },
                ]
                .spacing(14)
                .into(),
            );

            // Refresh only reloads the list: it used to switch to the Windows default, and agents pressing it to see
            // a new headset lost the one they had chosen. The default is used only when asked for.
            let refresh = row![
                text("New headset? Refresh the list.").size(12).color(t.muted),
                container(text("")).width(Length::Fill),
                btn(text("Refresh").size(12).font(bold()).color(t.primary)).padding([4, 6]).on_press(Message::RefreshDevices).style(style::text_button),
                btn(text("Use Windows default").size(12).font(bold()).color(t.primary)).padding([4, 6]).on_press(Message::UseDefaultDevices).style(style::text_button),
            ]
            .spacing(6)
            .align_y(iced::Alignment::Center);

            let test_voice = btn(
                container(
                    row![glyph_icon(icons::PLAY, 14.0, t.primary), text("Pre-shift check").size(14).font(bold()).color(t.primary)]
                        .spacing(8)
                        .align_y(iced::Alignment::Center),
                )
                .center_x(Length::Fill),
            )
            .width(Length::Fill)
            .padding([10, 0])
            .on_press(Message::OpenVoiceTest)
            .style(style::outline);

            let calls = section(calls_card_section(state));
            let mut body = if state.handles.server().hide_preshift {
                column![profile_row, voice, calls, refresh].spacing(12)
            } else {
                column![profile_row, voice, calls, test_voice, refresh].spacing(12)
            };
            if exposure_now(state) && call_audio_now(state) {
                body = body.push(exposure_text(state, 12.0));
            }
            if h.perf_step.load() > 0 {
                body = body.push(perf_text(state, 12.0));
            }
            body.into()
        }
    };

    let mut col = column![header, alert_banner(state), scrollable(body).height(Length::Fill).on_scroll(|_| Message::Scrolled)].spacing(12);
    if state.password.is_none() {
        let muted = !h.mic_master_enabled.is_on();
        col = col.push(
            btn(
                container(
                    row![
                        glyph_icon(icons::MIC, 16.0, Color::WHITE),
                        text(if muted { "Unmute microphone" } else { "Mute microphone" }).size(14).font(bold()).color(Color::WHITE),
                    ]
                    .spacing(8)
                    .align_y(iced::Alignment::Center),
                )
                .center_x(Length::Fill),
            )
            .width(Length::Fill)
            .padding([14, 0])
            .on_press(Message::ToggleMute)
            .style(if muted { style::danger } else { style::strong }),
        );
    }

    let panel = container(col).padding(14).width(Length::Fill).height(Length::Fill).style(move |_| container::Style {
        background: Some(panel_bg.into()),
        border: iced::Border { color: line, width: 1.0, radius: 16.0.into() },
        shadow: iced::Shadow::default(), // no shadows: see `style::NO_SHADOWS`
        ..Default::default()
    });
    // Press anywhere that is not a control to drag the (undecorated) window.
    iced::widget::mouse_area(container(panel).padding(4)).on_press(Message::DragWindow).into()
}

/// "Test my voice": record 20 s, then play the original and each feature's version, each with the words it gives.
/// `small` = the card's screen (with a Back button); otherwise a section of the Microphone page.
/// The pre-shift verdict banner and one row per check, with what to do about anything that is not a pass.
fn preshift_summary<'a>(state: &MainState, r: &'a crate::voice_test::Results) -> Element<'a, Message> {
    use crate::preshift::{overall_line, Verdict};
    let t = style::tokens_for(state.settings.theme_dark);
    let color = |v: Verdict| match v {
        Verdict::Pass => t.success,
        Verdict::Warn => t.warning,
        Verdict::Fail => t.danger,
    };
    let mut col = column![text(overall_line(r.verdict)).size(14).font(bold()).color(color(r.verdict))].spacing(6);
    for c in &r.checks {
        let mut line = column![row![
            text(c.label.as_str()).size(13).width(Length::Fill),
            text(c.value.as_str()).size(12).color(t.muted),
            text(c.verdict.word()).size(12).font(bold()).color(color(c.verdict)),
        ]
        .spacing(10)
        .align_y(iced::Alignment::Center)]
        .spacing(2);
        if !c.tip.is_empty() {
            line = line.push(text(c.tip.as_str()).size(12).color(t.muted));
        }
        col = col.push(line);
    }
    container(col).padding(10).width(Length::Fill).style(style::soft_box).into()
}

pub fn voice_test_panel(state: &MainState, small: bool) -> Element<'_, Message> {
    use crate::voice_test::{Phase, MIN_SECONDS, SECONDS};
    use super::icons;
    let t = style::tokens_for(state.settings.theme_dark);
    let vt = &state.voice_test;
    let mut col = column![].spacing(12);

    let mut head = row![glyph_icon(icons::MIC, 17.0, t.primary), text("Pre-shift check").size(16).font(bold())]
        .spacing(10)
        .align_y(iced::Alignment::Center);
    if small {
        head = head.push(container(text("")).width(Length::Fill)).push(
            btn(text("Back").size(12).font(bold()).color(t.primary)).padding([4, 6]).on_press(Message::CloseVoiceTest).style(style::text_button),
        );
    }
    col = col.push(head);

    if vt.running {
        match vt.progress.phase {
            Phase::Starting | Phase::Recording => {
                let secs = vt.progress.recorded_s;
                col = col
                    .push(text("Speak normally, as on a call. Read a few sentences aloud.").size(13))
                    .push(progress_bar(0.0..=SECONDS, secs).girth(Length::Fixed(8.0)).style(style::meter))
                    .push(
                        row![
                            text(if vt.progress.phase == Phase::Starting {
                                "Opening the microphone...".to_string()
                            } else {
                                format!("Recording: {secs:.0} s of {SECONDS:.0} s")
                            })
                            .size(12)
                            .color(t.muted),
                            container(text("")).width(Length::Fill),
                            progress_bar(0.0..=1.0, vt.progress.level).length(Length::Fixed(90.0)).girth(Length::Fixed(6.0)).style(style::meter),
                        ]
                        .spacing(8)
                        .align_y(iced::Alignment::Center),
                    );
                let finish = btn(text("Finish now").size(13).font(bold())).padding([8, 14]).style(style::outline);
                col = col.push(if secs >= MIN_SECONDS { finish.on_press(Message::StopVoiceTestRecording) } else { finish });
            }
            _ => {
                col = col
                    .push(text(if vt.progress.step.is_empty() { "Preparing..." } else { vt.progress.step.as_str() }).size(13))
                    .push(text("Making each version of your recording. This takes up to a minute.").size(12).color(t.muted));
            }
        }
        return col.into();
    }

    if let Some(e) = &vt.error {
        col = col.push(text(e.as_str()).size(12).color(t.danger));
    }

    match &vt.results {
        Some(r) => {
            if !r.checks.is_empty() {
                col = col.push(preshift_summary(state, r));
            }
            col = col.push(
                text("Play each one. Use headphones, so your speakers don't play into the mic.").size(12).color(t.muted),
            );
            for v in &r.versions {
                let playing = vt.playing.as_ref().is_some_and(|(k, _)| *k == v.key);
                let (icon, msg) = if playing {
                    (icons::STOP, Message::StopVoiceTestPlayback)
                } else {
                    (icons::PLAY, Message::PlayVoiceTest(v.key.clone()))
                };
                let play = btn(container(glyph_icon(icon, 15.0, Color::WHITE)).center_x(Length::Fill).center_y(Length::Fill))
                    .width(32)
                    .height(32)
                    .padding(0)
                    .on_press(msg)
                    .style(style::primary);
                let words: Element<'_, Message> = if !r.transcript_note.is_empty() {
                    text("").size(1).into()
                } else if v.transcript.is_empty() {
                    text("(no words recognised)").size(12).color(t.muted).into()
                } else {
                    text(format!("\u{201C}{}\u{201D}", v.transcript)).size(12).color(t.muted).into()
                };
                col = col.push(
                    container(
                        row![
                            play,
                            column![
                                text(v.label.as_str()).size(14).font(bold()).color(if playing { t.primary } else { t.text }),
                                words,
                            ]
                            .spacing(3)
                            .width(Length::Fill),
                        ]
                        .spacing(10)
                        .align_y(iced::Alignment::Start),
                    )
                    .padding(10)
                    .width(Length::Fill)
                    .style(style::soft_box),
                );
            }
            if !r.transcript_note.is_empty() {
                col = col.push(text(r.transcript_note.as_str()).size(12).color(t.muted));
            }
            if r.versions.len() == 1 {
                col = col.push(text("Your license has no cleaning features, so only the original is shown.").size(12).color(t.muted));
            }
            col = col.push(btn(text("Record again").size(13).font(bold())).padding([8, 14]).on_press(Message::StartVoiceTest).style(style::outline));
        }
        None => {
            col = col
                .push(
                    text(format!(
                        "Record {SECONDS:.0} seconds of your voice. We check your headset (voice level, background noise, \
                         distortion, dropouts) and this PC's speed, then you can hear it as it is, with noise removed, with \
                         background voices removed, with the accent and all together."
                    ))
                    .size(13),
                )
                .push(
                    btn(container(text("Start recording").size(14).font(bold()).color(Color::WHITE)).center_x(Length::Fill))
                        .width(Length::Fill)
                        .padding([11, 0])
                        .on_press(Message::StartVoiceTest)
                        .style(style::primary),
                )
                .push(text("Your call keeps working during the test.").size(12).color(t.muted));
        }
    }
    col.into()
}

/// The panel's body while the settings are locked: a password box (focused as it appears) with Unlock and Cancel.
fn password_box<'a>(state: &MainState, p: &super::PasswordPrompt) -> Element<'a, Message> {
    let tk = style::tokens_for(state.settings.theme_dark);
    let mut col = column![
        text("Settings are locked").size(16).font(bold()),
        text("Enter the password to open the full window.").size(13).color(tk.muted),
        text_input("Password", &p.input)
            .id(super::PASSWORD_FIELD_ID)
            .secure(true)
            .on_input(Message::PasswordInput)
            .on_submit(Message::SubmitPassword)
            .padding([10, 12])
            .size(14),
    ]
    .spacing(12);
    if let Some(line) = super::password_error_line(state, p) {
        col = col.push(text(line).size(13).color(red()));
    }
    let waiting = super::password_wait_left(state).is_some();
    col.push(
        row![
            btn(text("Cancel").size(13)).padding([9, 18]).on_press(Message::CancelPassword).style(style::outline),
            btn(text("Unlock").size(13).font(bold())).padding([9, 18]).on_press_maybe((!waiting).then_some(Message::SubmitPassword)).style(style::primary),
        ]
        .spacing(10),
    )
    .into()
}

fn home_tab(state: &MainState, wide: bool, win_w: f32) -> Element<'_, Message> {
    use super::icons;
    let dark = state.settings.theme_dark;
    let t = style::tokens_for(dark);
    let h = &state.handles;
    let mic_enabled = h.mic_master_enabled.is_on();
    // The mic card's own chip: Active / Paused / Muted (the header chip also folds in call-audio readiness).
    let mic_chip = match ui_logic::status_chip(mic_enabled, any_mic_stage_on(state), true) {
        StatusChip::Protected => ("Active", ChipKind::Ok),
        StatusChip::Paused => ("Paused", ChipKind::Off),
        _ => ("Muted", ChipKind::Bad),
    };
    let noise = h.mic_noise.is_on();
    let voices = h.mic_bvc.is_on();
    let accent = state.settings.accent_on;
    let studio = h.mic_studio.is_on();

    let percent = |v: f32| format!("{}%", (v.clamp(0.0, 1.0) * 100.0).round() as u32);
    let meter_row = |label: &'static str, v: f32| -> Element<'_, Message> {
        row![
            text(label).size(14).color(t.muted_strong).width(Length::Fixed(58.0)),
            progress_bar(0.0..=1.0, v.clamp(0.0, 1.0)).girth(Length::Fixed(9.0)).style(style::meter),
            text(percent(v)).size(13).color(t.muted).width(Length::Fixed(44.0)).align_x(iced::alignment::Horizontal::Right),
        ]
        .spacing(12)
        .align_y(iced::Alignment::Center)
        .into()
    };
    let signal = column![
        row![
            text("LIVE AUDIO SIGNAL").size(11).color(t.muted_strong).font(bold()),
            container(text("")).width(Length::Fill),
            status_dot_label(if mic_enabled { "Monitoring" } else { "Muted" }, if mic_enabled { t.success } else { t.danger }, t.muted_strong),
        ]
        .align_y(iced::Alignment::Center),
        // Before = raw mic peak (`EngineHandles::input_level`), After = peak of the processed frame
        // (`EngineHandles::level`, taken after the whole chain).
        meter_row("Before", state.input_level),
        meter_row("After", state.level),
    ]
    .spacing(14);

    let tile = |icon: &'static [u8], label: &'static str, on: bool, msg: Message| -> Element<'_, Message> {
        let ink = if on { t.primary } else { t.muted_strong };
        let mut r = row![glyph_icon(icon, 16.0, ink), text(label).size(13).font(bold()).width(Length::Fill)].spacing(8).width(Length::Fill).align_y(iced::Alignment::Center);
        if on {
            r = r.push(glyph_icon(icons::CHECK, 15.0, t.primary));
        }
        btn(container(r).width(Length::Fill).center_y(Length::Fill)).width(Length::FillPortion(1)).height(46).padding([0, 12]).on_press(msg).style(style::tile(on)).into()
    };
    let lic = allowed(state);
    let to_profile = Message::SelectTab(Tab::Profile);
    let t_noise = if lic.nc { tile(icons::WAVES, "Noise", noise, Message::ToggleMicNoise(!noise)) } else { tip(tile(icons::WAVES, "Noise", false, to_profile.clone()), locked_reason(state), dark) };
    let t_voices = if lic.bvc { tile(icons::HEADPHONES, "Background voices", voices, Message::ToggleMicBvc(!voices)) } else { tip(tile(icons::HEADPHONES, "Background voices", false, to_profile.clone()), locked_reason(state), dark) };
    let t_accent = if lic.accent { tile(icons::SPARKLES, "Accent", accent, Message::ToggleAccent(!accent)) } else { tip(tile(icons::SPARKLES, "Accent", false, to_profile), locked_reason(state), dark) };
    let t_studio = tile(icons::SLIDERS, "Studio", studio, Message::ToggleMicStudio(!studio));
    // Side by side only when the card is wide enough; otherwise a 2 x 2 grid so no label is squeezed.
    // Width left inside the card: the sidebar layout loses the sidebar and the page padding, the tab layout less.
    let inner = (if win_w >= WIDE_MIN { win_w - 254.0 - 60.0 } else { win_w - 36.0 }) - 48.0;
    let tiles: Element<'_, Message> = if !wide && inner >= 480.0 {
        row![t_noise, t_voices, t_accent, t_studio].spacing(10).into()
    } else {
        column![row![t_noise, t_voices].spacing(10), row![t_accent, t_studio].spacing(10)].spacing(10).into()
    };
    let modes = column![text("ENHANCEMENT MODE").size(11).color(t.muted_strong).font(bold()), tiles].spacing(14);

    let muted = !mic_enabled;
    let mute = btn(
        container(
            row![glyph_icon(icons::MIC, 16.0, Color::WHITE), text(if muted { "Unmute mic" } else { "Mute mic" }).size(14).font(bold())]
                .spacing(10)
                .align_y(iced::Alignment::Center),
        )
        .center_x(Length::Fill)
        .center_y(Length::Fill),
    )
    .width(Length::FillPortion(3))
    .height(46)
    .on_press(Message::ToggleMute)
    .style(move |th, s| if muted { style::danger(th, s) } else { style::strong(th, s) });
    // The engine plays only the processed signal to the monitor; there is no before/after switch yet.
    let hear = tip(
        btn(
            container(
                row![glyph_icon(icons::SPEAKER, 16.0, t.muted), text("Hear before / after").size(14).font(bold()).color(t.muted)]
                    .spacing(10)
                    .align_y(iced::Alignment::Center),
            )
            .center_x(Length::Fill)
            .center_y(Length::Fill),
        )
        .width(Length::FillPortion(2))
        .height(46)
        .style(style::outline)
        .into(),
        "Not available yet. Use Devices > Monitor to hear your processed voice.",
        dark,
    );

    let columns: Element<'_, Message> = if wide {
        row![container(signal).width(Length::FillPortion(5)), container(modes).width(Length::FillPortion(6))].spacing(40).into()
    } else {
        column![signal, modes].spacing(20).into()
    };
    let mut mic_col = column![
        card_head(
            state,
            icons::MIC,
            style::Accent::Blue,
            "Your microphone",
            Some(chip(mic_chip.0, mic_chip.1, dark)),
            "What others hear on the call",
            Some(toggler(mic_enabled).on_toggle(|_| Message::ToggleMute).size(26).style(style::toggle).into()),
        ),
        hrule(),
        columns,
        hrule(),
        row![mute, hear].spacing(14),
    ]
    .spacing(20);
    if accent {
        mic_col = mic_col.push(
            row![
                glyph_icon(icons::SPARKLES, 15.0, amber_text(dark)),
                text("Accent conversion adds about 0.5 s of delay.").size(13).color(amber_text(dark)),
            ]
            .spacing(8)
            .align_y(iced::Alignment::Center),
        );
    }

    let ready = speaker_ready(state);
    let spk_enabled = h.speaker_master_enabled.is_on();
    let call_on = call_audio_now(state);
    let spk_chip = if !call_on {
        ("Off", ChipKind::Off)
    } else if !ready {
        ("Not set up", ChipKind::Warn)
    } else if spk_enabled {
        ("Active", ChipKind::Ok)
    } else {
        ("Off", ChipKind::Off)
    };
    // On but without a source: "Set up". Otherwise the call-audio on / off switch.
    let setup_btn: Option<Element<'_, Message>> = if call_on && !ready {
        Some(icon_button(icons::SLIDERS, "Set up", Message::SelectTab(Tab::Devices), style::primary, Color::WHITE))
    } else {
        Some(call_audio_toggle(state, 26.0))
    };
    let mut spk_col = column![card_head(state, icons::PHONE, style::Accent::Amber, "Call audio", Some(chip(spk_chip.0, spk_chip.1, dark)), "What you hear from the caller", setup_btn)]
        .spacing(18);
    if !ready {
        let (abg, afg) = style::accent_colors(dark, style::Accent::Amber);
        spk_col = spk_col.push(
            row![
                container(glyph_icon(icons::SPEAKER_BOX, 16.0, afg))
                    .width(30)
                    .height(30)
                    .center_x(Length::Fixed(30.0))
                    .center_y(Length::Fixed(30.0))
                    .style(move |_| container::Style {
                        background: Some(abg.into()),
                        border: iced::Border { radius: 8.0.into(), ..Default::default() },
                        ..Default::default()
                    }),
                text(if call_on {
                    "Incoming audio isn't being cleaned yet. Set up a virtual cable to get started."
                } else {
                    "Call audio is off. Switch it on to clean what you hear from the caller too."
                })
                .size(13)
                .color(t.muted_strong),
            ]
            .spacing(12)
            .align_y(iced::Alignment::Center),
        );
    } else {
        spk_col = spk_col.push(setting_row(
            state,
            "Clean the caller's side",
            Some("Noise and background voices on what you hear"),
            spk_enabled,
            Message::ToggleSpeakerMasterEnabled,
        ));
    }

    column![card(mic_col), card(spk_col)].spacing(20).into()
}

/// `technical` (Advanced tab only) adds the underlying reason; the normal view stays plain.
fn bvc_note(state: &MainState, technical: bool) -> Option<Element<'_, Message>> {
    let selected = BvcBackend::from_index(state.handles.bvc_backend.load());
    match selected {
        BvcBackend::Hush if !state.handles.mic_bvc_available => Some(
            text(if technical {
                format!(
                    "Hush is unavailable: {}",
                    state.handles.mic_bvc_unavailable_reason.as_deref().unwrap_or("weya_nc.dll not found")
                )
            } else {
                "Background voice removal isn't available right now. Try another model in Advanced.".to_string()
            })
            .size(12)
            .style(text::danger)
            .into(),
        ),
        // The backend's own watchdog gave up on it after repeated stalls (see `EngineHandles::mic_hush_status`).
        BvcBackend::Hush if state.handles.mic_hush_status.as_ref().is_some_and(|s| s.is_bypassed()) => Some(
            text("Background voice removal stopped responding and was switched off for this session. Restart ClearSpeak to try again.")
            .size(12)
            .style(text::danger)
            .into(),
        ),
        BvcBackend::DeepFilter if !state.handles.mic_deep_filter_available => Some(
            text(if technical {
                format!(
                    "DeepFilterNet is unavailable: {}",
                    state.handles.mic_deep_filter_unavailable_reason.as_deref().unwrap_or("model failed to load")
                )
            } else {
                "Background voice removal isn't available right now. Try another model in Advanced.".to_string()
            })
            .size(12)
            .style(text::danger)
            .into(),
        ),
        BvcBackend::DeepFilter if technical => Some(
            text("A different noise and voice model (DeepFilterNet). Try it if the default doesn't suit your room.")
                .size(11)
                .style(text::secondary)
                .into(),
        ),
        BvcBackend::HushBpoV1 if !state.handles.mic_bpo_v1_available => Some(
            text(if technical {
                format!(
                    "bpo_v1 is unavailable: {}",
                    state.handles.mic_bpo_v1_unavailable_reason.as_deref().unwrap_or("model failed to load")
                )
            } else {
                "Background voice removal isn't available right now. Try another model in Advanced.".to_string()
            })
            .size(12)
            .style(text::danger)
            .into(),
        ),
        BvcBackend::HushBpoV1 if state.handles.mic_bpo_v1_status.as_ref().is_some_and(|s| s.is_bypassed()) => Some(
            text("Background voice removal stopped responding and was switched off for this session. Restart ClearSpeak to try again.")
            .size(12)
            .style(text::danger)
            .into(),
        ),
        BvcBackend::HushBpoV1 if technical => Some(
            text("An alternative version of the default model (Hush bpo_v1).")
                .size(11)
                .style(text::secondary)
                .into(),
        ),
        _ => None,
    }
}

fn microphone_tab(state: &MainState, _wide: bool) -> Element<'_, Message> {
    let h = &state.handles;
    let dark = state.settings.theme_dark;
    let t = style::tokens_for(dark);

    let lic = allowed(state);
    let mut col = column![gated_row(state, lic.nc, "Noise removal", Some("Fans, typing, traffic"), h.mic_noise.is_on(), Message::ToggleMicNoise)].spacing(26);
    col = col.push(gated_row(
        state,
        lic.bvc,
        "Background voice removal",
        Some("Removes other people talking near you. Choose the model in Advanced."),
        h.mic_bvc.is_on(),
        Message::ToggleMicBvc,
    ));
    if let Some(note) = bvc_note(state, false) {
        col = col.push(note);
    }
    col = col.push(select_row(
        state,
        "Noise reduction",
        pick_list(&ui_logic::NR_STRENGTH_NAMES[..], Some(ui_logic::nr_strength_name(h.mic_nr_strength.load())), Message::SelectNrStrength)
            .padding([9, 12])
            .text_size(13)
            .style(style::select)
            .into(),
    ));
    col = col.push(mic_boost_control(state, 14.0));
    col = col
        .push(setting_row(state, "Quiet nearby voices", Some("Fast. Lowers voices quieter than yours."), h.mic_voice_gate.is_on(), Message::ToggleMicVoiceGate))
        .push(admin_row(
            state,
            state.handles.server().rules.echo_cancel,
            "Echo removal",
            Some("Removes call audio from your speakers out of your mic. Not needed with headphones."),
            h.echo_cancel.is_on(),
            Message::ToggleEchoCancel,
        ))
        .push(gated_row(
            state,
            lic.accent,
            "Accent conversion",
            Some("Indian \u{2192} American English \u{00B7} keeps your own voice \u{00B7} adds about 0.3 s delay"),
            state.settings.accent_on,
            Message::ToggleAccent,
        ));

    // What the accent stage is REALLY doing (the switch only records the click): green = converting, amber = starting,
    // red = on but not converting, grey = off.
    let status = h.accent.status();
    let accent_color = match status.state {
        accent_onnx::pipeline::AccentState::Active => t.success,
        accent_onnx::pipeline::AccentState::Loading | accent_onnx::pipeline::AccentState::Starting => t.warning,
        accent_onnx::pipeline::AccentState::Paused | accent_onnx::pipeline::AccentState::Unavailable => t.danger,
        accent_onnx::pipeline::AccentState::Off => t.muted,
    };
    // No voice to choose in this build (the accent keeps the agent's own voice): just what the accent is doing.
    col = col.push(text(status.line()).size(12).color(accent_color));
    col = col.push(setting_row(state, "Studio voice", Some("Fuller, clearer tone"), h.mic_studio.is_on(), Message::ToggleMicStudio));
    col = col.push(select_row(
        state,
        "Studio preset",
        pick_list(
            &STUDIO_PRESET_NAMES[..],
            Some(studio_preset_name(studio_preset_from_index(h.mic_studio_preset.load()))),
            Message::SelectMicStudioPreset,
        )
        .padding([9, 12])
        .text_size(13)
        .style(style::select)
        .into(),
    ));
    column![card(col), card(voice_test_panel(state, false))].spacing(16).into()
}

fn call_audio_tab(state: &MainState) -> Element<'_, Message> {
    let h = &state.handles;
    // What the admin locks on this side (greyed out with a note).
    let rules = state.handles.server().rules;
    let dark = state.settings.theme_dark;
    let t = style::tokens_for(dark);
    let selected = tse_engine::SpeakerBvcBackend::from_index(h.speaker_bvc_backend.load());
    let note: Option<Element<'_, Message>> = match selected {
        tse_engine::SpeakerBvcBackend::Hush if !h.speaker_bvc_available => {
            Some(text("Background voice removal isn't available right now. Try another model.").size(12).style(text::danger).into())
        }
        tse_engine::SpeakerBvcBackend::DeepFilter if !h.speaker_deep_filter_available => {
            Some(text("Background voice removal isn't available right now. Try another model.").size(12).style(text::danger).into())
        }
        _ => None,
    };
    let ready = speaker_ready(state);
    let mut col = column![].spacing(22);
    if !call_audio_now(state) {
        col = col.push(text("Call audio is off. Switch it on in the Devices tab to clean what you hear from the caller.").size(13).color(t.muted_strong));
    } else if !ready {
        col = col.push(text("Call audio isn't set up yet. Choose your devices in the Devices tab.").size(13).color(amber_text(dark)));
    }
    // The caller's cleanup only runs on sound that goes through ClearSpeak: without a call-audio source the call app
    // plays straight to the headset (and a recording only copies it), so these switches would do nothing.
    if !ready && (h.speaker_noise.is_on() || state.settings.speaker_bvc_on) {
        col = col.push(
            text(
                "Noise removal and background voice removal for the caller are switched on but cannot work yet: \
                 in Devices, pick \"ClearSpeak Speaker\" as the call audio source, and in your call app set the speaker to \
                 \"Speakers (ClearSpeak Virtual Audio Device)\". Until then you hear the caller without cleanup.",
            )
            .size(13)
            .color(amber_text(dark)),
        );
    }
    let status_text = if ready {
        format!("Call audio: {}", status_label(state.speaker_status))
    } else if !call_audio_now(state) {
        "Call audio: Off".to_string()
    } else {
        "Call audio: Waiting for a source device".to_string()
    };
    col = col
        .push(row![text("\u{25CF}").size(10).color(t.success), text(status_text).size(15)].spacing(8).align_y(iced::Alignment::Center))
        .push(setting_row(state, "Call audio path enabled", None, h.speaker_master_enabled.is_on(), Message::ToggleSpeakerMasterEnabled))
        .push(if allowed(state).nc {
            admin_row(state, rules.speaker_noise, "Noise removal", None, h.speaker_noise.is_on(), Message::ToggleSpeakerNoise)
        } else {
            locked_row(state, "Noise removal")
        })
        // Its own switch (it used to be on only by picking a model in a list that started with "Off").
        .push(if allowed(state).bvc {
            admin_row(
                state,
                rules.speaker_bvc,
                "Background voice removal",
                Some("Removes other people talking near the caller"),
                state.settings.speaker_bvc_on,
                Message::ToggleSpeakerBvc,
            )
        } else {
            locked_row(state, "Background voice removal")
        });
    if state.settings.speaker_bvc_on {
        col = col.push(select_row(
            state,
            "Background voice model",
            pick_list(&SPEAKER_BVC_BACKEND_NAMES[1..], Some(selected.name()), Message::SelectSpeakerBvcBackend)
                .padding([9, 12])
                .text_size(13)
                .style(style::select)
                .into(),
        ));
    }
    if let Some(n) = note {
        col = col.push(n);
    }
    if state.settings.speaker_bvc_on && selected == tse_engine::SpeakerBvcBackend::DeepFilter {
        col = col.push(
            text("DeepFilterNet removes the caller's noise too, so Noise removal rests while it runs (both together made the caller quieter).")
                .size(12)
                .color(t.muted),
        );
    }
    // Strength only matters for Hush (DeepFilterNet and Off ignore it).
    if selected == tse_engine::SpeakerBvcBackend::Hush {
        col = col.push(select_row(
            state,
            "Background voice strength",
            pick_list(
                &ui_logic::NR_STRENGTH_NAMES[..],
                Some(ui_logic::nr_strength_name(h.speaker_nr_strength.load())),
                Message::SelectSpeakerNrStrength,
            )
            .padding([9, 12])
            .text_size(13)
            .style(style::select)
            .into(),
        ));
        col = col.push(
            text("Gentle keeps soft caller voices. Stronger settings remove more background but can make the caller quieter.")
                .size(12)
                .color(t.muted),
        );
    }
    col = col
        .push(admin_row(state, rules.speaker_studio, "Studio voice", None, h.speaker_studio.is_on(), Message::ToggleSpeakerStudio))
        .push(select_row(
            state,
            "Studio preset",
            pick_list(
                &STUDIO_PRESET_NAMES[..],
                Some(studio_preset_name(studio_preset_from_index(h.speaker_studio_preset.load()))),
                Message::SelectSpeakerStudioPreset,
            )
            .padding([9, 12])
            .text_size(13)
            .style(style::select)
            .into(),
        ));
    col = col
        .push(admin_row(
            state,
            rules.shock_guard,
            "Loud-sound protection",
            Some(if ready {
                "Caps screeches, tones and sudden loud sounds before they reach your ears"
            } else {
                "Turn on Call audio to protect your ears"
            }),
            h.speaker_shock_guard.is_on(),
            Message::ToggleShockGuard,
        ))
        .push(admin_row(
            state,
            rules.exposure_meter,
            "Listening exposure",
            Some("Shows how much of today's safe listening limit you have used, and warns at 80%"),
            exposure_now(state),
            Message::ToggleExposureMeter,
        ))
        .push(select_row(
            state,
            "Headset loudness",
            pick_list(
                &ui_logic::HEADSET_DB_NAMES[..],
                Some(ui_logic::headset_db_name(state.settings.headset_db_spl)),
                Message::SelectHeadsetDb,
            )
            .padding([9, 12])
            .text_size(13)
            .style(style::select)
            .into(),
        ));
    if exposure_now(state) && ready {
        col = col.push(exposure_text(state, 13.0));
    }
    if !ready {
        col = col.push(btn(text("Set up call audio").size(14).font(bold())).padding([12, 20]).on_press(Message::SelectTab(Tab::Devices)).style(style::primary));
    }
    container(card(col)).max_width(900).into()
}

fn transcript_tab(state: &MainState) -> Element<'_, Message> {
    use super::icons;
    let dark = state.settings.theme_dark;
    let t = style::tokens_for(dark);
    let status = state.handles.transcript.status();
    let color = match status.state {
        asr_onnx::pipeline::TranscriptState::Listening | asr_onnx::pipeline::TranscriptState::Transcribing => t.success,
        asr_onnx::pipeline::TranscriptState::Loading => t.warning,
        asr_onnx::pipeline::TranscriptState::Unavailable => t.danger,
        asr_onnx::pipeline::TranscriptState::Off => t.muted,
    };
    let lock = state.handles.server().rules.transcript;
    let transcript_now = crate::license_gate::locked_or(lock, state.settings.transcript_on);
    let sub = match lock {
        crate::license_gate::Mode::Agent => "Saved automatically for this call",
        crate::license_gate::Mode::On => "Kept on by your admin",
        crate::license_gate::Mode::Off => "Switched off by your admin",
    };
    let mut col = column![row![
        column![text("Live transcript").size(16).font(bold()), text(sub).size(13).color(t.muted)].spacing(4),
        toggler(transcript_now)
            .on_toggle_maybe((lock == crate::license_gate::Mode::Agent).then_some(Message::ToggleTranscript))
            .size(26)
            .style(style::toggle),
        container(text("")).width(Length::Fill),
        text("\u{25CF}").size(11).color(color),
        text(status.line()).size(13).color(color),
    ]
    .spacing(24)
    .align_y(iced::Alignment::Center)]
    .spacing(20);
    // A call being recorded automatically (switched on and set up in the Call recording tab).
    let recording = state.handles.recording();
    if let Some(rec) = &recording {
        col = col.push(recording_line(rec, &t));
        if let Some(p) = live_form_panel(state, &t) {
            col = col.push(p);
        }
    }
    if transcript_now || recording.is_some() {
        let (lines, partial) = state.handles.transcript.snapshot(500);
        let all: Vec<(u32, String)> = ui_logic::labelled_lines(&lines);
        let shown = ui_logic::filter_lines(&all, &state.transcript_query);
        let mut body = column![].spacing(7);
        if all.is_empty() && partial.is_empty() {
            body = body.push(text("Say something - your words appear here.").size(14).color(t.muted));
        } else if shown.is_empty() && partial.is_empty() {
            body = body.push(text("No lines match your search.").size(14).color(t.muted));
        }
        for (secs, line) in shown {
            // Two colours: the caller's lines stand out from the agent's own.
            let who = if line.starts_with("Caller:") { t.primary } else { t.text };
            body = body.push(text(format!("[{}] {}", asr_onnx::pipeline::fmt_time(*secs), line)).size(14).color(who));
        }
        if !partial.is_empty() && state.transcript_query.trim().is_empty() {
            body = body.push(text(format!("... {partial}")).size(14).color(t.muted));
        }
        let search = container(
            row![
                glyph_icon(icons::SEARCH, 16.0, t.muted),
                text_input("Search transcript", &state.transcript_query).on_input(Message::TranscriptSearch).padding(0).size(14).style(style::bare_input),
            ]
            .spacing(12)
            .align_y(iced::Alignment::Center),
        )
        .padding([13, 16])
        .width(Length::Fill)
        .style(style::field);
        col = col
            .push(search)
            .push(container(scrollable(body).height(Length::Fixed(300.0)).anchor_bottom().on_scroll(|_| Message::Scrolled)).padding([0, 6]).width(Length::Fill))
            .push(
                row![
                    icon_button(icons::COPY, "Copy", Message::CopyTranscript, style::primary, Color::WHITE),
                    icon_button(icons::DOWNLOAD, "Export", Message::ExportTranscript, style::primary, Color::WHITE),
                    icon_button(icons::FOLDER, "Open folder", Message::OpenTranscriptFolder, style::primary, Color::WHITE),
                    icon_button(icons::TRASH, "Clear", Message::ClearTranscript, style::danger, Color::WHITE),
                ]
                .spacing(10),
            )
            .push(text("Saved automatically for this call").size(12).color(t.muted));
    }
    // Saved files: how long to keep them, and delete them all (works with the transcript on or off).
    {
        use crate::transcript_files::{keep_name, KEEP_NAMES};
        let admin_days = state.handles.server().keep_days;
        let keep: Element<'_, Message> = if admin_days > 0 {
            text(format!("{admin_days} days (set by your admin)")).size(13).into()
        } else {
            pick_list(&KEEP_NAMES[..], Some(keep_name(state.settings.transcript_keep_days)), Message::SelectTranscriptKeep)
                .width(Length::Fixed(120.0))
                .padding([6, 10])
                .text_size(13)
                .style(style::select)
                .into()
        };
        col = col.push(
            row![
                text("Keep saved transcripts").size(13).color(t.muted),
                keep,
                container(text("")).width(Length::Fill),
                icon_button(
                    icons::TRASH,
                    if state.delete_transcripts_armed.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(10)) {
                        "Confirm delete all"
                    } else {
                        "Delete all"
                    },
                    Message::DeleteAllTranscripts,
                    style::danger,
                    Color::WHITE
                ),
            ]
            .spacing(12)
            .align_y(iced::Alignment::Center),
        );
    }
    if let Some(note) = &state.transcript_note {
        col = col.push(text(note.as_str()).size(12).color(t.muted));
    }
    card(col)
}

/// "● Recording call in eyeBeam - 02:13" (red), or "● On hold" (amber).
fn recording_line<'a>(rec: &crate::ipc::RecordingWire, t: &style::Tokens) -> Element<'a, Message> {
    let (color, what) = if rec.paused { (t.warning, "On hold") } else { (t.danger, "Recording") };
    row![
        text("\u{25CF}").size(11).color(color),
        text(format!("{what} call in {} - {}", rec.app, asr_onnx::pipeline::fmt_time(rec.secs))).size(13).color(color),
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center)
    .into()
}

/// The newest call recordings with Play and Show in folder.
fn recent_recordings_list<'a>(state: &'a MainState, t: &style::Tokens) -> Element<'a, Message> {
    let mut col = column![text("Recent recordings").size(15).font(bold())].spacing(8);
    if state.recent_recordings.is_empty() {
        col = col.push(text("No recordings yet.").size(13).color(t.muted));
    }
    for r in &state.recent_recordings {
        let len = if r.secs == 0 { String::new() } else { format!("{}:{:02}", r.secs / 60, r.secs % 60) };
        let mut line = row![
            text(r.name.clone()).size(13).width(Length::Fill),
            text(len).size(13).color(t.muted),
            btn(text("Play").size(13)).padding([6, 14]).on_press(Message::PlayRecording(r.path.clone())).style(style::outline),
            btn(text("Show in folder").size(13)).padding([6, 14]).on_press(Message::ShowRecording(r.path.clone())).style(style::outline),
        ]
        .spacing(12)
        .align_y(iced::Alignment::Center);
        // The call's CRM form: being filled (between calls), ready to check, or checked.
        if let Some(status) = r.form.as_deref() {
            let (label, open) = match status {
                "pending" => ("Form: filling...", false),
                "reviewed" => ("Form (checked)", true),
                "done" => ("Form: check", true),
                _ => ("Form (partial)", true),
            };
            let b = btn(text(label).size(13)).padding([6, 14]).style(if status == "done" { style::primary } else { style::outline });
            line = line.push(if open { b.on_press(Message::OpenCallForm(r.path.clone())) } else { b });
            if matches!(status, "failed" | "unavailable") && r.has_transcript {
                line = line.push(btn(text("Fill again").size(13)).padding([6, 14]).on_press(Message::FillCallForm(r.path.clone())).style(style::outline));
            }
        } else if r.has_transcript {
            // Recorded before forms were filled (or with the form switched off): fill it now.
            line = line.push(btn(text("Fill form").size(13)).padding([6, 14]).on_press(Message::FillCallForm(r.path.clone())).style(style::outline));
        }
        col = col.push(line);
    }
    if let Some(note) = &state.recording_note {
        col = col.push(text(note.as_str()).size(12).color(t.warning));
    }
    col.into()
}

/// One call's CRM form, filled from its transcript on this PC: every field can be corrected, then saved as checked
/// and copied for the CRM.
fn call_form_panel<'a>(f: &'a crate::call_form::Shown, note: Option<&'a String>, t: &style::Tokens) -> Element<'a, Message> {
    let name = f.path.file_name().map(|n| n.to_string_lossy().trim_end_matches(".form.json").to_string()).unwrap_or_default();
    let (about, warn) = match (f.reviewed, f.status.as_str()) {
        (true, _) => ("Checked by you. Change anything and save again.".to_string(), false),
        (_, "done") => ("Filled from the call. Check every field before you use it, the email above all.".to_string(), false),
        (_, "pending") => ("Being filled: this is done between calls.".to_string(), false),
        _ => (
            format!("Only phone, email, ZIP and state could be found{}.", f.error.as_deref().map(|e| format!(" ({e})")).unwrap_or_default()),
            true,
        ),
    };
    let mut col = column![
        row![
            text("Call form").size(15).font(bold()).width(Length::Fill),
            btn(text("Close").size(13)).padding([6, 14]).on_press(Message::CloseCallForm).style(style::outline),
        ]
        .align_y(iced::Alignment::Center),
        text(name).size(12).color(t.muted),
        text(about).size(13).color(if warn { t.warning } else { t.muted }),
    ]
    .spacing(8);
    for (i, ((_, label, value), options)) in f.rows.iter().zip(&f.options).enumerate() {
        let hint = if options.is_empty() { String::new() } else { options.join(" / ") };
        col = col.push(
            row![
                text(label.as_str()).size(13).width(Length::Fixed(160.0)),
                text_input(&hint, value).on_input(move |v| Message::CallFormEdit(i, v)).padding([6, 10]).size(13),
            ]
            .spacing(12)
            .align_y(iced::Alignment::Center),
        );
    }
    col = col.push(
        row![
            btn(text("Save as checked").size(13)).padding([8, 16]).on_press(Message::SaveCallForm).style(style::primary),
            btn(text("Copy all").size(13)).padding([8, 16]).on_press(Message::CopyCallForm).style(style::outline),
        ]
        .spacing(12),
    );
    if let Some(n) = note {
        col = col.push(text(n.as_str()).size(12).color(t.muted));
    }
    container(col).padding(14).style(style::soft_box).into()
}

/// What has been heard so far for the call form (name, phone, address, ...), each with Copy; the whole form is in
/// the Call form tab.
fn live_form_panel<'a>(state: &'a MainState, t: &style::Tokens) -> Option<Element<'a, Message>> {
    let lf = state.live_form.as_ref()?;
    let mut col = column![row![
        text("\u{25CF}").size(11).color(t.success),
        text("Call form, live").size(15).font(bold()).width(Length::Fill),
        btn(text("Open the Call form").size(12)).padding([4, 12]).on_press(Message::SelectTab(Tab::CallForm)).style(style::outline),
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center)]
    .spacing(8);
    let mut any = false;
    for f in &lf.form {
        let value = lf.value(&f.key);
        if value.is_empty() {
            continue;
        }
        any = true;
        col = col.push(
            row![
                text(f.label.as_str()).size(13).width(Length::Fixed(160.0)),
                text(value.clone()).size(14).font(bold()).width(Length::Fill),
                btn(text("Copy").size(12)).padding([4, 12]).on_press(Message::CopyLiveValue(value)).style(style::outline),
            ]
            .spacing(12)
            .align_y(iced::Alignment::Center),
        );
    }
    if !any {
        col = col.push(text(live_form_waiting(state)).size(13).color(t.muted));
    }
    Some(container(col).padding(14).style(style::soft_box).into())
}

fn live_form_waiting(state: &MainState) -> &'static str {
    if crate::license_gate::locked_or(state.handles.server().rules.transcript, state.settings.transcript_on) {
        "Listening for the caller's name, phone, address and email..."
    } else {
        "Needs the live transcript: switch it on in the Transcript tab."
    }
}

/// The Call form tab: this call's answers, filled as they are said (each can be corrected and copied), and the
/// questions themselves (changed here when the admin leaves the form to the agent).
fn call_form_tab(state: &MainState) -> Element<'_, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let mode = crate::call_form::admin_mode();
    let on = crate::call_form::enabled(state.handles.server().rules.call_form, state.settings.call_form_on);
    let mut col = column![].spacing(18);
    if !on {
        let why = if mode == crate::license_gate::Mode::Off {
            "Switched off by your admin."
        } else {
            "The call form is switched off. Switch it on in the Call recording tab (Fill the call form)."
        };
        col = col.push(text(why).size(13).color(t.muted));
    } else if let Some(lf) = &state.live_form {
        let recorded = lf.recorded_at.is_some();
        let about = match (lf.in_call, recorded, lf.model.as_deref()) {
            (true, _, _) => "On a call: answers appear as they are said. Correct anything by typing over it.",
            (false, true, None) => "Call ended: the rest of the form is being filled (it takes a minute or two).",
            (false, true, Some("done")) => "Filled. Check every answer before you paste it into the CRM.",
            (false, true, Some(_)) => "Only what was heard during the call could be filled.",
            (false, false, _) => "From the live transcript (this call is not recorded, so only what was heard is filled). Press New call when the next call starts.",
        };
        let mut form_col = column![
            row![
                text("This call").size(16).font(bold()).width(Length::Fill),
                btn(text("Copy all").size(13)).padding([6, 14]).on_press(Message::CopyLiveForm).style(style::primary),
                btn(text("New call").size(13)).padding([6, 14]).on_press(Message::LiveFormNewCall).style(style::outline),
            ]
            .spacing(10)
            .align_y(iced::Alignment::Center),
            text(about).size(13).color(t.muted),
        ]
        .spacing(10);
        if lf.found.is_empty() && lf.edits.is_empty() {
            form_col = form_col.push(text(live_form_waiting(state)).size(13).color(t.muted));
        }
        for f in &lf.form {
            let value = lf.value(&f.key);
            let hint = if f.options.is_empty() { String::new() } else { f.options.join(" / ") };
            let key = f.key.clone();
            let edited = lf.edits.contains_key(&f.key);
            form_col = form_col.push(
                row![
                    text(f.label.as_str()).size(13).width(Length::Fixed(170.0)).color(if edited { t.primary } else { t.text }),
                    text_input(&hint, &value).on_input(move |v| Message::LiveFormEdit(key.clone(), v)).padding([6, 10]).size(13),
                    btn(text("Copy").size(12)).padding([4, 12]).on_press_maybe((!value.is_empty()).then(|| Message::CopyLiveValue(value.clone()))).style(style::outline),
                ]
                .spacing(12)
                .align_y(iced::Alignment::Center),
            );
        }
        col = col.push(container(form_col).padding(16).style(style::soft_box));
    }
    col = col.push(questions_panel(state, mode, &t));
    scrollable(col.padding(iced::Padding { top: 0.0, right: 14.0, bottom: 0.0, left: 0.0 })).into()
}

/// The questions of the form: shown, and changed here when the admin leaves the form to the agent.
fn questions_panel<'a>(state: &'a MainState, mode: crate::license_gate::Mode, t: &style::Tokens) -> Element<'a, Message> {
    let editable = crate::call_form::form_editable(mode);
    let mut col = column![].spacing(10);
    match &state.form_draft {
        Some(draft) if editable => {
            col = col.push(
                row![
                    text("Questions").size(16).font(bold()).width(Length::Fill),
                    btn(text("Start from the CRM form").size(13)).padding([6, 14]).on_press(Message::FormEditPreset(true)).style(style::outline),
                    btn(text("Built-in form").size(13)).padding([6, 14]).on_press(Message::FormEditPreset(false)).style(style::outline),
                ]
                .spacing(10)
                .align_y(iced::Alignment::Center),
            );
            col = col.push(text("Question, type, the choices (comma separated, for choice / multi) and a hint of what it means.").size(12).color(t.muted));
            for (i, q) in draft.iter().enumerate() {
                let choices = matches!(q.kind, "choice" | "multi");
                let mut r = row![
                    text_input("Question", &q.label).on_input(move |v| Message::FormEditLabel(i, v)).padding([6, 10]).size(13).width(Length::FillPortion(3)),
                    pick_list(&crate::call_form::KIND_NAMES[..], Some(q.kind), move |k| Message::FormEditKind(i, k)).text_size(13).width(Length::Fixed(110.0)),
                ]
                .spacing(8)
                .align_y(iced::Alignment::Center);
                if choices {
                    r = r.push(text_input("Choices: a, b, c", &q.options).on_input(move |v| Message::FormEditOptions(i, v)).padding([6, 10]).size(13).width(Length::FillPortion(3)));
                }
                r = r.push(text_input("Hint (optional)", &q.hint).on_input(move |v| Message::FormEditHint(i, v)).padding([6, 10]).size(13).width(Length::FillPortion(3)));
                r = r.push(btn(text("\u{2191}").size(13)).padding([4, 10]).on_press_maybe((i > 0).then_some(Message::FormEditUp(i))).style(style::outline));
                r = r.push(btn(text("Remove").size(12)).padding([4, 10]).on_press(Message::FormEditRemove(i)).style(style::outline));
                col = col.push(r);
            }
            col = col.push(
                row![
                    btn(text("+ Add question").size(13)).padding([6, 14]).on_press(Message::FormEditAdd).style(style::outline),
                    iced::widget::Space::new().width(Length::Fill),
                    btn(text("Cancel").size(13)).padding([8, 16]).on_press(Message::FormEditCancel).style(style::outline),
                    btn(text("Save").size(13)).padding([8, 16]).on_press(Message::FormEditSave).style(style::primary),
                ]
                .spacing(10)
                .align_y(iced::Alignment::Center),
            );
        }
        _ => {
            let form = state.live_form.as_ref().filter(|lf| !lf.in_call).map(|lf| lf.form.clone()).unwrap_or_else(crate::call_form::load_form);
            let mut head = row![text("Questions").size(16).font(bold()).width(Length::Fill)].spacing(10).align_y(iced::Alignment::Center);
            if editable {
                head = head.push(btn(text("Edit questions").size(13)).padding([6, 14]).on_press(Message::FormEditStart).style(style::primary));
            }
            col = col.push(head);
            col = col.push(
                text(if editable { "Add, remove or change the questions. Start from your CRM's form if you like." } else { "Set by your admin." })
                    .size(12)
                    .color(t.muted),
            );
            for f in form {
                let kind = crate::call_form::kind_name(f.kind);
                let detail = if f.options.is_empty() { kind.to_string() } else { format!("{kind}: {}", f.options.join(", ")) };
                col = col.push(row![text(f.label).size(13).width(Length::Fixed(200.0)), text(detail).size(12).color(t.muted)].spacing(12));
            }
        }
    }
    if let Some(n) = &state.form_note {
        col = col.push(text(n.as_str()).size(12).color(t.warning));
    }
    container(col).padding(16).style(style::soft_box).into()
}

/// Call recording: on/off, and which of the three ways finds where each call starts and ends.
fn recording_tab(state: &MainState) -> Element<'_, Message> {
    use crate::call_session::{METHOD_API, METHOD_EYEBEAM, METHOD_SCREEN, METHOD_VOICE};
    let t = style::tokens_for(state.settings.theme_dark);
    let s = &state.settings;
    let lock = state.handles.server().rules.record;
    let record_now = crate::license_gate::locked_or(lock, s.record_calls);
    let about = match lock {
        crate::license_gate::Mode::Agent => "Each call gets its own files: audio (you on the left, the caller on the right) and the transcript.",
        crate::license_gate::Mode::On => "Kept on by your admin. Each call gets its own audio file and transcript.",
        crate::license_gate::Mode::Off => "Switched off by your admin: calls are not recorded on this PC.",
    };
    let mut col = column![row![
        column![text("Record calls automatically").size(16).font(bold()), text(about).size(13).color(t.muted),]
            .spacing(4)
            .width(Length::Fill),
        toggler(record_now)
            .on_toggle_maybe((lock == crate::license_gate::Mode::Agent).then_some(Message::ToggleRecordCalls))
            .size(26)
            .style(style::toggle),
    ]
    .spacing(24)
    .align_y(iced::Alignment::Center)]
    .spacing(18);

    match state.handles.recording() {
        Some(rec) => {
            col = col.push(recording_line(&rec, &t));
            if !rec.caller_side {
                col = col.push(
                    text("Only your side is being recorded: the call app's speaker does not go through ClearSpeak (set up call audio in Devices).")
                        .size(12)
                        .color(t.warning),
                );
            }
        }
        None if record_now => col = col.push(text("Waiting for a call.").size(13).color(t.muted)),
        None => {}
    }
    if let Some(p) = live_form_panel(state, &t) {
        col = col.push(p);
    }
    let form_lock = state.handles.server().rules.call_form;
    let form_about = match form_lock {
        crate::license_gate::Mode::Agent => {
            "During a call, phone, email, ZIP and state show here as they are said. After the call, the whole CRM form is filled on this PC, for you to check and copy."
        }
        crate::license_gate::Mode::On => "Kept on by your admin. During a call the key details show here; after it, the whole form is filled.",
        crate::license_gate::Mode::Off => "Switched off by your admin.",
    };
    col = col.push(
        row![
            column![
                text("Fill the call form").size(14).font(bold()),
                text(form_about).size(12).color(t.muted),
            ]
            .spacing(2)
            .width(Length::Fill),
            toggler(crate::call_form::enabled(form_lock, s.call_form_on))
                .on_toggle_maybe((form_lock == crate::license_gate::Mode::Agent).then_some(Message::ToggleCallForm))
                .size(22)
                .style(style::toggle),
        ]
        .spacing(24)
        .align_y(iced::Alignment::Center),
    );
    if let Some(f) = &state.call_form {
        col = col.push(call_form_panel(f, state.call_form_note.as_ref(), &t));
    } else if let Some(n) = &state.call_form_note {
        col = col.push(text(n.as_str()).size(12).color(t.warning));
    }
    col = col.push(recent_recordings_list(state, &t));

    // The Admin Server may set the method and which sides are kept; then the choices are shown, not changeable.
    let wire = state.handles.server();
    let method_now = wire.record_method.unwrap_or(s.record_method);
    let method_locked = wire.record_method.is_some();
    match wire.record_sides {
        crate::call_recorder::SIDES_AGENT => {
            col = col.push(text("Your admin records your side only: the caller is not saved.").size(13).color(t.muted))
        }
        crate::call_recorder::SIDES_CALLER => {
            col = col.push(text("Your admin records the caller's side only: your voice is not saved.").size(13).color(t.muted))
        }
        _ => {}
    }
    col = col.push(text("How calls are found").size(15).font(bold()));
    if method_locked {
        col = col.push(text("Set by your admin.").size(12).color(t.muted));
    }
    // Locked: a click is ignored (`blocked_by_policy`), the admin's method stays selected.
    let option = move |m: u8, title: &'static str, about: &'static str| -> Element<'_, Message> {
        column![
            iced::widget::radio(title, m, Some(method_now), Message::SelectRecordMethod).size(18).text_size(14),
            container(text(about).size(12).color(t.muted)).padding(iced::Padding { left: 30.0, ..Default::default() }),
        ]
        .spacing(4)
        .into()
    };
    col = col
        .push(option(
            METHOD_SCREEN,
            "1. VICIdial agent screen (no password)",
            "Reads the VICIdial page open in the browser: a recording per customer, named with their number. Keep the VICIdial page on the visible tab.",
        ))
        .push(option(
            METHOD_VOICE,
            "2. Caller's voice",
            "A recording starts when a call app has the mic and the caller is heard, and stops after 60 s without the caller. Needs call audio set up (Devices); without it the microphone alone is used.",
        ))
        .push(option(
            METHOD_API,
            "3. VICIdial API (needs an API password)",
            "Asks the dialer directly, once a second. Most exact; needs an API user from the VICIdial admin.",
        ))
        .push(option(
            METHOD_EYEBEAM,
            "4. eyeBeam call (no VICIdial)",
            "For eyeBeam without VICIdial: a recording starts when eyeBeam starts a call and stops when it hangs up (a hold of up to 2 min stays in the same file). Other call apps are not recorded.",
        ));

    if method_now == METHOD_API {
        let field = |label: &'static str, hint: &'static str, value: &str, msg: fn(String) -> Message| -> Element<'_, Message> {
            row![
                text(label).size(13).width(Length::Fixed(150.0)),
                text_input(hint, value).on_input(msg).padding([8, 10]).size(13),
            ]
            .spacing(12)
            .align_y(iced::Alignment::Center)
            .into()
        };
        let pass_hint = if s.vicidial_api_pass.is_empty() { "Password" } else { "Saved - type to replace" };
        let mut api = column![
            field("Server address", "http://dialer/vicidial/non_agent_api.php", &s.vicidial_url, Message::VicidialUrl),
            field("API user", "API user", &s.vicidial_api_user, Message::VicidialApiUser),
            row![
                text("API password").size(13).width(Length::Fixed(150.0)),
                text_input(pass_hint, &state.vici_pass_input)
                    .secure(true)
                    .on_input(Message::VicidialPassInput)
                    .on_submit(Message::SaveVicidialPass)
                    .padding([8, 10])
                    .size(13),
                btn(text("Save password").size(13)).padding([8, 14]).on_press(Message::SaveVicidialPass).style(style::outline),
            ]
            .spacing(12)
            .align_y(iced::Alignment::Center),
            field("Agent's VICIdial ID", "e.g. 1001", &s.vicidial_agent_user, Message::VicidialAgentUser),
        ]
        .spacing(10)
        .padding(iced::Padding { left: 30.0, ..Default::default() });
        if let Some(note) = &state.vici_note {
            api = api.push(text(note.as_str()).size(12).color(t.muted));
        }
        col = col.push(api);
    }

    let signal = state.handles.record_signal();
    if !signal.is_empty() {
        col = col.push(row![text("Now:").size(13).font(bold()), text(signal).size(13).color(t.muted)].spacing(8));
    }
    if !crate::call_session::METHODS.contains(&s.record_method) {
        col = col.push(text("Pick one of the four.").size(12).color(t.warning));
    }
    col = col.push(
        text("Files are kept in the transcripts folder (Transcript tab: Open folder, Keep saved transcripts, Delete all).")
            .size(12)
            .color(t.muted),
    );
    card(col)
}

/// A few small bars that follow the microphone level (a live "signal detected" mark).
fn level_bars<'a>(level: f32, color: Color) -> Element<'a, Message> {
    let mut r = row![].spacing(3).align_y(iced::Alignment::Center);
    for (i, w) in [0.45f32, 0.8, 1.0, 0.7, 0.5].iter().enumerate() {
        let lit = (level * 6.0 * w).clamp(0.0, 1.0);
        let height = 6.0 + 16.0 * lit.max(0.15) * (1.0 - 0.05 * i as f32);
        r = r.push(container(text("")).width(3).height(height).style(move |_| container::Style {
            background: Some(color.into()),
            border: iced::Border { radius: 2.0.into(), ..Default::default() },
            ..Default::default()
        }));
    }
    r.into()
}

fn devices_tab(state: &MainState, wide: bool) -> Element<'_, Message> {
    use super::icons;
    let dark = state.settings.theme_dark;
    let t = style::tokens_for(dark);
    let ready = speaker_ready(state);
    // One on/off switch per route. Microphone: on = not muted. Call audio (source + speakers) shares one switch.
    let call_on = call_audio_now(state);
    let mic_on = state.handles.mic_master_enabled.is_on();
    let mic_switch: Element<'_, Message> = toggler(mic_on).on_toggle(|_| Message::ToggleMute).size(24).style(style::toggle).into();
    let call_switch = || -> Element<'_, Message> { call_audio_toggle(state, 24.0) };

    let signal = state.input_level > 0.02;
    let mic_card = card(
        column![
            card_head(state, icons::MIC, style::Accent::Blue, "Microphone input", None, "What others hear from you", Some(mic_switch)),
            select_row(
                state,
                "Input device",
                mic_select(state),
            ),
            mic_missing_hint(state),
            hrule(),
            row![
                glyph_icon(icons::PULSE, 15.0, if signal { t.success } else { t.muted }),
                text(if signal { "Signal detected" } else { "No signal yet" }).size(13).color(if signal { t.success } else { t.muted }),
                container(text("")).width(Length::Fill),
                level_bars(state.input_level, t.primary),
            ]
            .spacing(8)
            .align_y(iced::Alignment::Center),
        ]
        .spacing(22),
    );
    let out_card = card(
        column![
            card_head(state, icons::SPEAKER, style::Accent::Green, "Speaker output", None, "What you hear from the caller", Some(call_switch())),
            select_row(
                state,
                "Output device",
                device_select(
                    crate::device_rules::only_virtual(&state.devices.render, false),
                    &state.settings.real_speaker_output_device_id,
                    state.devices.default_render.as_deref(),
                    "Default speakers",
                    Message::SelectRealSpeakerOutput,
                ),
            ),
            hrule(),
            row![
                glyph_icon(icons::SPEAKER, 15.0, if call_on { t.success } else { t.muted }),
                text(if call_on { "Output ready" } else { "Call audio is off" }).size(13).color(if call_on { t.success } else { t.muted }),
            ]
            .spacing(8)
            .align_y(iced::Alignment::Center),
        ]
        .spacing(22),
    );

    let capture_chip = if !call_on {
        chip("Off", ChipKind::Off, dark)
    } else if ready {
        chip("Selected", ChipKind::Ok, dark)
    } else {
        chip("Not selected", ChipKind::Warn, dark)
    };
    let capture = card(
        column![
            card_head(
                state,
                icons::SPEAKER_BOX,
                style::Accent::Amber,
                "Speaker-source capture",
                Some(capture_chip),
                "Independent virtual cable for incoming call cleanup",
                Some(call_switch()),
            ),
            select_row(
                state,
                "Capture endpoint",
                device_select(
                    crate::device_rules::call_source_choices(&state.devices, state.settings.virtual_mic_target_id.as_deref()),
                    &state.settings.virtual_speaker_source_id,
                    None,
                    "Not selected",
                    Message::SelectSpeakerSource,
                ),
            ),
            container(
                row![
                    glyph_icon(icons::HELP, 16.0, t.muted),
                    text("Use a separate virtual cable from your microphone input so the caller audio stays isolated.").size(13).color(t.muted_strong).width(Length::Fill),
                    btn(text("Install guide").size(12)).padding([7, 12]).on_press(Message::OpenInstallGuide).style(style::outline),
                ]
                .spacing(12)
                .align_y(iced::Alignment::Center),
            )
            .padding([13, 16])
            .width(Length::Fill)
            .style(style::soft_box),
        ]
        .spacing(22),
    );

    // Not on the product page but needed by the app: where the cleaned voice goes, and the test monitor.
    let virtual_mic = card(
        column![
            card_head(
                state,
                icons::MIC,
                style::Accent::Purple,
                "Virtual microphone",
                None,
                "Where ClearSpeak sends your cleaned voice",
                Some(toggler(state.handles.virtual_mic.is_on()).on_toggle(Message::ToggleVirtualMic).size(24).style(style::toggle).into()),
            ),
            select_row(
                state,
                "Send cleaned audio to",
                device_select(
                    crate::device_rules::virtual_target_choices(&state.devices.render),
                    &state.settings.virtual_mic_target_id,
                    None,
                    "Not selected",
                    Message::SelectMicTarget,
                ),
            ),
            container(
                text(match crate::device_rules::meeting_mic_label(&state.devices, state.settings.virtual_mic_target_id.as_deref().unwrap_or("")) {
                    Some(mic) => format!("In Meet, Zoom, Teams or your dialer, set the microphone to {mic}."),
                    None => "In Meet, Zoom, Teams or your dialer, set the microphone to the microphone end of the device above.".to_string(),
                })
                .size(13)
                .color(t.muted_strong),
            )
                .padding([13, 16])
                .width(Length::Fill)
                .style(style::soft_box),
        ]
        .spacing(22),
    );
    let monitor = card(
        column![
            card_head(state, icons::HEADPHONES, style::Accent::Blue, "Monitor my processed mic", None, "For testing only. Plays your cleaned voice back to you", None),
            setting_row(state, "Hear my processed mic", None, state.handles.monitor.is_on(), Message::ToggleMonitor),
            select_row(
                state,
                "Play it on",
                device_select(state.devices.render.clone(), &state.settings.monitor_device_id, None, "Not selected", Message::SelectMonitorDevice),
            ),
        ]
        .spacing(22),
    );

    column![grid2(mic_card, out_card, wide), capture, grid2(virtual_mic, monitor, wide)].spacing(20).into()
}

fn advanced_tab(state: &MainState, wide: bool) -> Element<'_, Message> {
    use super::icons;
    let dark = state.settings.theme_dark;
    let t = style::tokens_for(dark);
    let h = &state.handles;
    let selected = BvcBackend::from_index(h.bvc_backend.load());

    let mut processing = column![
        card_head(state, icons::SLIDERS, style::Accent::Purple, "Processing", None, "Balance quality and responsiveness.", None),
        select_row(
            state,
            "Background voice model",
            pick_list(&BVC_BACKEND_NAMES[..], Some(selected.name()), Message::SelectBvcBackend).padding([9, 12]).text_size(13).style(style::select).into(),
        ),
    ]
    .spacing(18);
    if let Some(n) = bvc_note(state, true) {
        processing = processing.push(n);
    }
    // The call-audio model's technical reason belongs here too (its plain message is on the Call audio tab).
    let spk_reason = match tse_engine::SpeakerBvcBackend::from_index(h.speaker_bvc_backend.load()) {
        tse_engine::SpeakerBvcBackend::Hush if !h.speaker_bvc_available => h.speaker_bvc_unavailable_reason.clone(),
        tse_engine::SpeakerBvcBackend::DeepFilter if !h.speaker_deep_filter_available => h.speaker_deep_filter_unavailable_reason.clone(),
        _ => None,
    };
    if let Some(reason) = spk_reason {
        processing = processing.push(text(format!("Call audio model unavailable: {reason}")).size(12).style(text::danger));
    }
    processing = processing
        .push(disabled_select(state, "Accent conversion quality", "Balanced"))
        .push(select_row(
            state,
            "CPU limit",
            pick_list(&super::CPU_LIMIT_NAMES[..], Some(super::cpu_limit_name(state.settings.cpu_limit_tenths)), Message::SelectCpuLimit)
                .padding([9, 12])
                .text_size(13)
                .style(style::select)
                .into(),
        ))
        .push(text("How much of the PC the accent may use. The voice is the same at every limit; a lower limit leaves less room on a busy PC. Applies the next time ClearSpeak starts.").size(12).color(t.muted))
        .push(setting_row(
            state,
            "Save CPU automatically",
            Some("When this PC can't keep up, pause Studio (and let Transcript catch up later), then caller voice removal, then use lighter noise removal, one at a time, and bring them back when it can. Accent pauses and resumes by itself. Your switches stay as you set them."),
            h.perf_auto.is_on(),
            Message::TogglePerfAuto,
        ))
        .push(
            row![
                btn(text("Low CPU mode").size(13)).padding([9, 14]).on_press(Message::EnableLowCpuMode).style(style::outline),
                text("Pauses background voice removal and Studio. Noise removal stays on.").size(12).color(t.muted).width(Length::Fill),
            ]
            .spacing(12)
            .align_y(iced::Alignment::Center),
        );
    if h.perf_step.load() > 0 {
        processing = processing.push(perf_text(state, 12.0));
    }
    if state.show_low_cpu_suggestion {
        processing = processing.push(text("\u{26A0} Your PC is struggling to keep up. Try Low CPU mode.").size(12).color(amber_text(dark)));
    }

    let behavior = column![
        card_head(state, icons::SHIELD, style::Accent::Blue, "App behavior", None, "Keep ClearSpeak ready when you need it.", None),
        setting_row(state, "Start with computer", Some("Open ClearSpeak when you sign in."), state.settings.start_with_windows, Message::ToggleStartWithWindows),
        disabled_setting_row(state, "Show notifications", "Get feedback when audio changes.", false),
        disabled_setting_row(state, "Share diagnostics", "Help improve ClearSpeak with anonymous data.", false),
    ]
    .spacing(22);

    let cap = |s: &'static str| -> Element<'static, Message> {
        container(text(s).size(11).font(iced::Font::MONOSPACE)).padding([6, 9]).style(style::keycap).into()
    };
    let shortcuts = column![
        card_head(state, icons::CLIPBOARD, style::Accent::Amber, "Keyboard shortcuts", None, "Quick controls while you are on a call.", None),
        row![
            text("Mute microphone").size(14).color(t.muted_strong),
            cap("Ctrl"),
            text("+").size(12).color(t.muted),
            cap("Shift"),
            text("+").size(12).color(t.muted),
            cap("M"),
        ]
        .spacing(10)
        .align_y(iced::Alignment::Center),
    ]
    .spacing(20);

    // Diagnostics and reset: not on the product page, kept because they are how problems are found.
    let io = state.io_counters_snapshot;
    let sio = state.speaker_io_counters_snapshot;
    let accent_line = if state.settings.accent_on {
        let s = h.accent.status();
        format!("{:.2} / {:.0} ms", s.rtf, s.latency_ms)
    } else {
        "off".to_string()
    };
    let cpu_line = state.cpu_percent.map_or("measuring...".to_string(), |p| format!("{p:.0} %"));
    let status_dot_color = status_color(state.status);
    let diag_row = |label: &'static str, value: String| -> Element<'_, Message> {
        row![container(text(label).size(13).color(t.muted_strong)).width(Length::Fill), text(value).size(13)].into()
    };
    let mut diagnostics = column![
        card_head(state, icons::PULSE, style::Accent::Green, "Diagnostics", None, "What the engine is doing right now.", None),
        row![
            text("\u{25CF}").size(14).color(Color::from_rgb(status_dot_color.r, status_dot_color.g, status_dot_color.b)),
            text(format!("Engine: {}", status_label(state.status))).size(13),
        ]
        .spacing(8),
        diag_row("Mic dropped frames", io.dropped_frames.to_string()),
        diag_row("Mic input overruns", io.input_overruns.to_string()),
        diag_row("Mic output underruns", io.output_underruns.to_string()),
        diag_row("Accent speed / added delay", accent_line),
        diag_row("Call audio underruns", sio.output_underruns.to_string()),
        diag_row("CPU (this app, all cores)", cpu_line),
        diag_row("ClearSpeak version", env!("CARGO_PKG_VERSION").to_string()),
        row![
            btn(text("Export logs").size(13)).padding([9, 14]).on_press(Message::ExportLogs).style(style::outline),
            btn(text(if state.reset_armed { "Click again to reset everything" } else { "Reset to defaults" }).size(13))
                .padding([9, 14])
                .on_press(Message::ResetDefaults)
                .style(move |th, s| if state.reset_armed { style::danger(th, s) } else { style::outline(th, s) }),
        ]
        .spacing(10),
    ]
    .spacing(14);
    if let Some(note) = &state.diag_note {
        diagnostics = diagnostics.push(text(note.as_str()).size(12).color(t.muted));
    }

    column![grid2(card(processing), card(behavior), wide), card(shortcuts), card(diagnostics)].spacing(20).into()
}

#[cfg(test)]
mod link_line_tests {
    use super::link_line;
    use crate::ipc::LinkWire;
    use crate::server_link::conn::{CONNECTED, UNKNOWN, UNREACHABLE};

    #[test]
    fn the_agent_sees_whether_the_admin_server_is_reached_and_what_waits() {
        let now = 1_000_000;
        assert_eq!(link_line(&LinkWire { state: UNKNOWN, ..Default::default() }, now), None);
        let (ok, bad) = link_line(&LinkWire { state: CONNECTED, last_ok: now, ..Default::default() }, now).unwrap();
        assert!(!bad && ok.contains("connected") && ok.contains("nothing waiting"));
        let (off, bad) = link_line(&LinkWire { state: UNREACHABLE, last_ok: now - 600, waiting: 3, why: "timed out".into() }, now).unwrap();
        assert!(bad && off.contains("Not connected") && off.contains("10 min ago") && off.contains("3 items kept on this PC"), "{off}");
    }
}
