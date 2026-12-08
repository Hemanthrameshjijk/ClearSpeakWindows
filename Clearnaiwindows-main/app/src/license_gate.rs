//! Turns the license state into what the engine may run. Lives in the engine (the always-on process), so closing the
//! window or editing the window's toggles does not get around it.
//!
//! Licensed: the features in the token. Not signed in, a license that no longer works here, or a clock turned back:
//! the three processing features are off and the microphone passes through untouched (calls keep working).
//!
//! An Admin Server's policy (`server_link::policy`) can narrow this further: a feature is allowed only when the token
//! has it and the policy's mode is not `off`; mode `on` keeps it switched on. No policy = every licensed feature is the
//! agent's choice, as before.

use crate::settings::Settings;
use license::Status;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Allowed {
    pub nc: bool,
    pub bvc: bool,
    pub accent: bool,
}

impl Allowed {
    pub const ALL: Allowed = Allowed { nc: true, bvc: true, accent: true };
    pub const NONE: Allowed = Allowed { nc: false, bvc: false, accent: false };
}

/// What the admin's policy says about one feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum Mode {
    /// The agent's own switch (also: no policy).
    #[default]
    Agent,
    /// Switched on and locked.
    On,
    /// Hidden and off.
    Off,
}

/// The policy's modes for the three licensed features. The default (all `Agent`) is today's behaviour.
/// Also the live transcript and call recording, which are not licensed features: `On` / `Off` lock them, `Agent` leaves
/// the agent's own switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Rules {
    pub nc: Mode,
    pub bvc: Mode,
    pub accent: Mode,
    pub transcript: Mode,
    pub record: Mode,
    /// The speaker (call audio) side: the whole path, its stages and the hearing protection.
    pub call_audio: Mode,
    pub speaker_noise: Mode,
    pub speaker_bvc: Mode,
    pub speaker_studio: Mode,
    pub echo_cancel: Mode,
    pub shock_guard: Mode,
    pub exposure_meter: Mode,
    /// Filling the call form after a call.
    pub call_form: Mode,
}

/// What a locked-or-not switch is now: the admin's lock, else the agent's own choice. Pure.
pub fn locked_or(mode: Mode, own: bool) -> bool {
    match mode {
        Mode::On => true,
        Mode::Off => false,
        Mode::Agent => own,
    }
}

impl Rules {
    /// Allowed = in the license and not `off` in the policy.
    pub fn narrow(&self, a: Allowed) -> Allowed {
        Allowed { nc: a.nc && self.nc != Mode::Off, bvc: a.bvc && self.bvc != Mode::Off, accent: a.accent && self.accent != Mode::Off }
    }

    /// The features to keep switched on: licensed and `on` in the policy.
    pub fn forced(&self, a: Allowed) -> Allowed {
        Allowed { nc: a.nc && self.nc == Mode::On, bvc: a.bvc && self.bvc == Mode::On, accent: a.accent && self.accent == Mode::On }
    }

    /// Something is off by the admin's choice (for the window's "turned off by your admin" note).
    pub fn any_off(&self) -> bool {
        [self.nc, self.bvc, self.accent].contains(&Mode::Off)
    }
}

pub fn allowed(status: &Status) -> Allowed {
    match status {
        Status::Licensed(p) => Allowed { nc: p.has_feature("nc"), bvc: p.has_feature("bvc"), accent: p.has_feature("accent") },
        Status::Ended | Status::SignIn => Allowed::NONE,
    }
}

/// The state for these settings on this PC at `now`. A clock more than a day behind the latest time seen counts as no license.
pub fn status_for(settings: &Settings, devices: &[String], now: u64, registry_mark: u64) -> Status {
    let seen = settings.last_seen_at.max(registry_mark);
    if crate::clock_guard::rolled_back(seen, now) {
        return Status::Ended;
    }
    let token = crate::dpapi::unprotect(&settings.license_key);
    if let Some(s) = crate::dev_code::status(&token, now) {
        return s;
    }
    let token = current_token(settings, devices, now);
    license::status(&token, &crate::license_key::PUBLIC_KEY, devices, now)
}

/// The token the gate checks: on an activated PC the one from its latest check-in, unless a newer license was pasted
/// by hand.
pub fn current_token(settings: &Settings, devices: &[String], now: u64) -> String {
    crate::online_license::best_token(&crate::dpapi::unprotect(&settings.license_key), devices, now)
}

/// Keeps on what the policy locks on (`forced`, already limited to licensed features). Only ever turns things on,
/// and only what the engine can run (a BVC model that is not available stays off).
pub fn force_on(h: &crate::shared::EngineHandles, forced: Allowed, s: &crate::settings::Settings) {
    use tse_engine::BvcBackend;
    if forced.nc && !h.mic_noise.is_on() {
        h.mic_noise.set(true);
    }
    if forced.bvc && !h.mic_bvc.is_on() {
        let ok = match BvcBackend::from_index(s.mic_bvc_backend) {
            BvcBackend::Off => false,
            BvcBackend::Hush => h.mic_bvc_available,
            BvcBackend::DeepFilter => h.mic_deep_filter_available,
            BvcBackend::HushBpoV1 => h.mic_bpo_v1_available,
        };
        if ok {
            h.mic_bvc.set(true);
        }
    }
    if forced.accent && h.accent.voice() == 0 {
        h.accent.set_voice(s.accent_voice_index().max(1));
    }
}

/// Who the stored license (`token`, already unprotected) was issued to, for naming their log folder. A dev code counts
/// too. `None` when not signed in or the token is not a correctly signed license.
pub fn holder_name(token: &str) -> Option<String> {
    if let Some(Status::Licensed(p)) = crate::dev_code::status(token, 0) {
        return Some(p.name);
    }
    license::token::signed_name(token, &crate::license_key::PUBLIC_KEY)
}

/// A feature the license allows again (renewed, clock fixed, back on the right PC) comes back as the user had it:
/// the saved settings were never changed by the gate, so they still say what the user wants.
pub fn restore(h: &crate::shared::EngineHandles, before: Allowed, now: Allowed, s: &crate::settings::Settings) {
    use tse_engine::{BvcBackend, SpeakerBvcBackend};
    if now.nc && !before.nc {
        h.mic_noise.set(s.mic_noise_on);
        h.speaker_noise.set(s.speaker_noise_on);
    }
    if now.bvc && !before.bvc {
        let mic_ok = match BvcBackend::from_index(s.mic_bvc_backend) {
            BvcBackend::Off => false,
            BvcBackend::Hush => h.mic_bvc_available,
            BvcBackend::DeepFilter => h.mic_deep_filter_available,
            BvcBackend::HushBpoV1 => h.mic_bpo_v1_available,
        };
        h.mic_bvc.set(s.mic_bvc_on && mic_ok);
        let spk_ok = match SpeakerBvcBackend::from_index(s.speaker_bvc_backend) {
            SpeakerBvcBackend::Off => false,
            SpeakerBvcBackend::Hush => h.speaker_bvc_available,
            SpeakerBvcBackend::DeepFilter => h.speaker_deep_filter_available,
        };
        h.speaker_bvc.set(s.speaker_bvc_on && spk_ok);
    }
    if now.accent && !before.accent {
        h.accent.set_voice(s.accent_effective_voice());
    }
}

/// The speaker-side switches as the admin's locks leave them: locked on or off, else the agent's own. Speaker noise and
/// speaker voices also need their licensed feature (`allowed`) and voices a model that can run. Pure.
pub fn speaker_wanted(rules: &Rules, allowed: Allowed, s: &Settings, spk_bvc_ok: bool) -> [bool; 5] {
    [
        locked_or(rules.echo_cancel, s.echo_cancel_on),
        allowed.nc && locked_or(rules.speaker_noise, s.speaker_noise_on),
        allowed.bvc && spk_bvc_ok && locked_or(rules.speaker_bvc, s.speaker_bvc_on),
        locked_or(rules.speaker_studio, s.speaker_studio_on),
        locked_or(rules.shock_guard, s.speaker_shock_guard_on),
    ]
}

/// Applies the admin's speaker-side locks (engine). A locked switch is set every pass; when a lock is lifted
/// (`prev` locked, now the agent's) the switch goes back to the agent's own setting. Unlocked switches are left alone.
pub fn apply_speaker_locks(h: &crate::shared::EngineHandles, rules: &Rules, prev: &Rules, allowed: Allowed, s: &Settings) {
    use tse_engine::SpeakerBvcBackend;
    let mut backend = SpeakerBvcBackend::from_index(s.speaker_bvc_backend);
    // Locked on while no model was ever picked on this PC (the default): use Hush, or DeepFilterNet if Hush cannot run,
    // as the agent's own switch does. Without this "On, locked" did nothing on a new PC.
    if rules.speaker_bvc == Mode::On && backend == SpeakerBvcBackend::Off {
        backend = locked_on_backend(h.speaker_bvc_available, h.speaker_deep_filter_available);
        if backend != SpeakerBvcBackend::Off && h.speaker_bvc_backend.load() != backend.to_index() {
            h.speaker_bvc_backend.store(backend.to_index());
        }
    }
    let spk_ok = match backend {
        SpeakerBvcBackend::Off => false,
        SpeakerBvcBackend::Hush => h.speaker_bvc_available,
        SpeakerBvcBackend::DeepFilter => h.speaker_deep_filter_available,
    };
    let want = speaker_wanted(rules, allowed, s, spk_ok);
    let modes = [
        (rules.echo_cancel, prev.echo_cancel),
        (rules.speaker_noise, prev.speaker_noise),
        (rules.speaker_bvc, prev.speaker_bvc),
        (rules.speaker_studio, prev.speaker_studio),
        (rules.shock_guard, prev.shock_guard),
    ];
    let toggles = [&h.echo_cancel, &h.speaker_noise, &h.speaker_bvc, &h.speaker_studio, &h.speaker_shock_guard];
    for ((now, before), (t, w)) in modes.iter().zip(toggles.iter().zip(want)) {
        if (*now != Mode::Agent || *before != Mode::Agent) && t.is_on() != w {
            t.set(w);
        }
    }
}

/// The caller background-voice model to use when the admin locks it on and none was picked: Hush, else DeepFilterNet,
/// else Off (neither can run on this PC). Pure.
pub fn locked_on_backend(hush_ok: bool, deep_filter_ok: bool) -> tse_engine::SpeakerBvcBackend {
    use tse_engine::SpeakerBvcBackend as B;
    if hush_ok {
        B::Hush
    } else if deep_filter_ok {
        B::DeepFilter
    } else {
        B::Off
    }
}

/// Switches off whatever the license does not allow. Only ever turns things off.
pub fn enforce(h: &crate::shared::EngineHandles, a: Allowed) {
    if !a.nc {
        h.mic_noise.set(false);
        h.speaker_noise.set(false);
    }
    if !a.bvc {
        h.mic_bvc.set(false);
        h.speaker_bvc.set(false);
    }
    if !a.accent {
        h.accent.set_voice(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token_with(feat: &[&str]) -> Status {
        Status::Licensed(license::Payload {
            v: 1,
            lid: "l".into(),
            org: "o".into(),
            uid: "u".into(),
            email: String::new(), orgname: String::new(),
            name: "A".into(),
            dev: vec![],
            min: 2,
            feat: feat.iter().map(|s| s.to_string()).collect(),
            iat: 0,
            exp: u64::MAX,
            oc: vec![],
        })
    }

    #[test]
    fn without_a_working_license_nothing_is_allowed() {
        assert_eq!(allowed(&Status::Ended), Allowed::NONE);
        assert_eq!(allowed(&Status::SignIn), Allowed::NONE, "until someone signs in, the mic passes through untouched");
    }

    #[test]
    fn a_license_allows_exactly_its_features() {
        assert_eq!(allowed(&token_with(&["nc", "accent"])), Allowed { nc: true, bvc: false, accent: true });
        assert_eq!(allowed(&token_with(&[])), Allowed::NONE);
        assert_eq!(allowed(&token_with(&["nc", "bvc", "accent"])), Allowed::ALL);
    }

    #[test]
    fn the_policy_narrows_what_the_license_allows_and_never_widens_it() {
        let lic = Allowed { nc: true, bvc: false, accent: true };
        assert_eq!(Rules::default().narrow(lic), lic, "no policy: as today");
        assert_eq!(Rules::default().forced(lic), Allowed::NONE);
        let r = Rules { nc: Mode::On, bvc: Mode::On, accent: Mode::Off, ..Default::default() };
        assert_eq!(r.narrow(lic), Allowed { nc: true, bvc: false, accent: false }, "off hides; on cannot add an unlicensed feature");
        assert_eq!(r.forced(lic), Allowed { nc: true, bvc: false, accent: false }, "only licensed features are kept on");
        assert!(r.any_off() && !Rules::default().any_off());
        assert_eq!(r.narrow(Allowed::NONE), Allowed::NONE);
    }

    #[test]
    fn locked_on_features_are_switched_on() {
        let s = crate::settings::Settings::default();
        let h = crate::shared::EngineHandles::new_from_settings(
            &s, true, None, true, None, true, None, vec![], true, None, true, None,
        );
        h.mic_noise.set(false);
        h.accent.set_voice(0);
        force_on(&h, Allowed { nc: true, bvc: false, accent: true }, &s);
        assert!(h.mic_noise.is_on());
        assert!(h.accent.voice() > 0);
        force_on(&h, Allowed::NONE, &s);
        assert!(h.mic_noise.is_on(), "force_on never switches anything off");
    }

    #[test]
    fn a_turned_back_clock_means_no_license() {
        let mut s = Settings::default();
        s.last_seen_at = 10_000_000;
        assert_eq!(status_for(&s, &[], 10_000_000 - 2 * 86_400, 0), Status::Ended);
        assert_eq!(status_for(&s, &[], 10_000_000 + 60, 0), Status::SignIn, "a right clock and no license: sign in");
        let reg_only = Settings::default();
        assert_eq!(status_for(&reg_only, &[], 10_000_000 - 2 * 86_400, 10_000_000), Status::Ended, "the registry mark counts too");
    }

    #[test]
    fn features_come_back_as_the_user_had_them_when_the_license_allows_again() {
        let mut s = crate::settings::Settings::default();
        s.mic_noise_on = true;
        s.mic_bvc_on = true;
        s.accent_on = true;
        let h = crate::shared::EngineHandles::new_from_settings(
            &s, true, None, true, None, true, None, vec![], true, None, true, None,
        );
        let all = Allowed { nc: true, bvc: true, accent: true };
        enforce(&h, Allowed::NONE);
        assert!(!h.mic_noise.is_on() && !h.mic_bvc.is_on());
        restore(&h, Allowed::NONE, all, &s);
        assert!(h.mic_noise.is_on() && h.mic_bvc.is_on(), "back on after renewal");
        assert_eq!(h.accent.voice(), s.accent_effective_voice());
        // Still allowed: nothing is touched (a feature the user switched off stays off).
        h.mic_noise.set(false);
        restore(&h, all, all, &s);
        assert!(!h.mic_noise.is_on());
    }

    #[test]
    fn locked_on_picks_a_model_that_can_run() {
        use tse_engine::SpeakerBvcBackend as B;
        assert_eq!(locked_on_backend(true, true), B::Hush);
        assert_eq!(locked_on_backend(false, true), B::DeepFilter);
        assert_eq!(locked_on_backend(false, false), B::Off);
    }
}
