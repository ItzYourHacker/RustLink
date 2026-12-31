use std::time::{Duration, Instant};

use serde_json::Value;

use super::{Player, State, Timer};
use crate::audio::resource::Resource;
use crate::audio::scratch::Style;
use crate::audio::tape::Motion;
use crate::js;
use crate::log;

const TICK: Duration = Duration::from_millis(10);
const DRAIN: Duration = Duration::from_millis(750);
const RAMP_GRACE_MS: f64 = 500.0;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Volume,
    Tape,
    Both,
    Scratch,
    Unknown,
}

impl Kind {
    fn fades(self) -> bool {
        matches!(self, Self::Volume | Self::Both)
    }

    fn winds(self) -> bool {
        matches!(self, Self::Tape | Self::Both)
    }
}

struct Section {
    duration: f64,
    kind: Kind,
    curve: Option<String>,
}

impl Section {
    fn read(fading: &Value, name: &str) -> Option<Self> {
        let section = js::at(fading, name);
        let duration = js::at(section, "duration").as_f64().filter(|duration| *duration > 0.0)?;
        let kind = match js::at(section, "type").as_str() {
            None | Some("" | "volume") => Kind::Volume,
            Some("tape") => Kind::Tape,
            Some("both") => Kind::Both,
            Some("scratch") => Kind::Scratch,
            Some(_) => Kind::Unknown,
        };
        let curve = js::at(section, "curve").as_str().filter(|curve| !curve.is_empty()).map(str::to_owned);
        Some(Self { duration, kind, curve })
    }

    fn curve(&self) -> &str {
        self.curve.as_deref().unwrap_or_default()
    }

    fn slowing_style(&self, otherwise: Style) -> Style {
        match self.curve() {
            style @ ("wash" | "backspin" | "baby" | "stop") => Style::named(style),
            _ => otherwise,
        }
    }

    fn wind_down(&self, audio: &Resource, duration: f64, style: Style) {
        if self.kind.fades() {
            audio.fade_to(0.0, duration, self.curve());
        }
        if self.kind.winds() {
            audio.tape_to(duration, Motion::Stop, self.curve.as_deref());
        }
        if self.kind == Kind::Scratch {
            audio.scratch_to(duration, style);
        }
    }

    fn silence(&self, audio: &Resource) {
        if self.kind.fades() {
            audio.set_fade(0.0);
        }
        if self.kind.winds() {
            audio.tape_to(0.0, Motion::Stop, None);
        }
        if self.kind == Kind::Scratch {
            audio.scratch_to(0.0, Style::Stop);
        }
    }

    fn effects_done(&self, audio: &Resource) -> bool {
        let (tape, scratch) = (audio.tape_done(), audio.scratch_done());
        match self.kind {
            Kind::Tape => tape,
            Kind::Scratch => scratch,
            Kind::Both => tape && scratch,
            Kind::Volume | Kind::Unknown => true,
        }
    }
}

impl State {
    fn fading_section(&mut self, name: &str) -> Option<Section> {
        log!("debug", "Player", "[Fading] Executing fading action '{name}' for guild {}", self.guild);
        if js::at(&self.fading, "enabled") != &Value::Bool(true) {
            return None;
        }
        let section = Section::read(&self.fading, name)?;
        if matches!(section.kind, Kind::Tape | Kind::Scratch) {
            self.snapshot_position();
        }
        Some(section)
    }

    pub(super) fn reset_fades(&mut self) {
        self.end_timer = None;
        self.pause_timer = None;
        self.stop_timer = None;
        self.start_fade_pending = false;
    }

    pub(super) fn arm_start_fade(&mut self, resource: &Resource) {
        if let Some(section) = self.fading_section("trackStart") {
            section.silence(resource);
            self.start_fade_pending = true;
        }
    }

    pub(super) fn prepare_seek_fade(&mut self, resource: &Resource) {
        if let Some(section) = self.fading_section("seek") {
            section.silence(resource);
        }
    }

    fn full_volume(&self) -> f64 {
        self.ducking.as_ref().map_or(1.0, |ducking| ducking.volume(1.0))
    }

    pub(super) fn fade_in(&mut self) {
        let Some(section) = self.fading_section("trackStart").filter(|_| self.start_fade_pending) else { return };
        let Some(audio) = self.current_audio() else { return };
        self.start_fade_pending = false;
        if section.kind.fades() {
            audio.fade_to(self.full_volume(), section.duration, section.curve());
        }
        if section.kind.winds() {
            audio.tape_to(section.duration, Motion::Start, section.curve.as_deref());
        }
        if section.kind == Kind::Scratch {
            audio.scratch_to(section.duration, section.curve.as_deref().map_or(Style::Random, Style::named));
        }
    }

    pub(super) fn fade_after_seek(&mut self) {
        let volume = self.full_volume();
        self.rise("seek", volume, false);
    }

    pub(super) fn fade_after_resume(&mut self) {
        self.rise("resume", 1.0, true);
    }

    fn rise(&mut self, name: &str, volume: f64, from_still: bool) {
        let Some(section) = self.fading_section(name) else { return };
        let Some(audio) = self.current_audio() else { return };
        if section.kind.fades() {
            audio.set_fade(0.0);
            audio.fade_to(volume, section.duration, section.curve());
        }
        if section.kind.winds() {
            if from_still {
                audio.tape_to(0.0, Motion::Stop, None);
            }
            audio.tape_to(section.duration, Motion::Start, section.curve.as_deref());
        }
        if section.kind == Kind::Scratch {
            if from_still {
                audio.scratch_to(0.0, Style::Stop);
            }
            audio.scratch_to(section.duration, Style::Start);
        }
    }

    fn when_wound_down(
        &self,
        section: Section,
        audio: Resource,
        waits_for_effects: bool,
        finish: fn(&mut Self),
    ) -> Timer {
        let player = self.me.clone();
        Timer::of(&tokio::spawn(async move {
            let started = Instant::now();
            let mut timer = tokio::time::interval(TICK);
            timer.tick().await;
            loop {
                timer.tick().await;
                let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                let settled = !waits_for_effects || section.effects_done(&audio);
                if (elapsed >= section.duration && settled) || elapsed > section.duration + RAMP_GRACE_MS {
                    break;
                }
            }
            tokio::time::sleep(DRAIN).await;
            if let Some(player) = player.upgrade() {
                Player::run(&player, finish);
            }
        }))
    }

    pub(super) fn fade_out_and_pause(&mut self) -> bool {
        let Some(section) = self.fading_section("pause") else { return false };
        let Some(audio) = self.current_audio() else { return false };
        log!("debug", "Player", "Pause fade triggered for guild {}", self.guild);
        self.end_timer = None;
        section.wind_down(&audio, section.duration, section.slowing_style(Style::Wash));
        self.pause_timer = Some(self.when_wound_down(section, audio, true, |state| {
            if let Some(connection) = &mut state.connection {
                connection.pause("requested");
            }
            state.pause_timer = None;
        }));
        true
    }

    pub(super) fn fade_out_and_stop(&mut self) -> bool {
        let Some(section) = self.fading_section("trackStop") else { return false };
        let Some(audio) = self.current_audio() else { return false };
        section.wind_down(&audio, section.duration, section.slowing_style(Style::Stop));
        self.stop_timer = Some(self.when_wound_down(section, audio, false, |state| {
            state.stopping = false;
            state.stop_timer = None;
            state.end_stream("stopped");
        }));
        true
    }

    fn may_end(&self, identifier: &str) -> bool {
        !self.updating && !self.stopping && self.track.as_ref().is_some_and(|track| track.info.identifier == identifier)
    }

    pub(super) fn schedule_end(&mut self, start: f64) {
        self.end_timer = None;
        let Some(track) = &self.track else { return };
        let total = track.length();
        let has_end = track.end().is_some_and(|end| end > 0.0) || track.info.is_stream;
        let rate = self.rate();
        let remaining = (total - start).max(0.0) / if rate > 0.0 { rate } else { 1.0 };
        let section = Section::read(&self.fading, "trackEnd");
        let has_fade = section.as_ref().is_some_and(|section| section.duration > 0.0);
        if total <= 0.0 || !(has_fade || has_end) {
            return;
        }
        let fade = section.as_ref().map_or(0.0, |section| section.duration.min(remaining));
        if section.as_ref().is_some_and(|section| matches!(section.kind, Kind::Tape | Kind::Scratch)) {
            self.snapshot_position();
        }
        self.end_timer = Some(self.after((remaining - fade).max(0.0), move |state| {
            state.end_timer = None;
            state.reach_end(section.as_ref(), fade);
        }));
    }

    fn reach_end(&mut self, section: Option<&Section>, fade: f64) {
        let Some(audio) = self.current_audio() else { return };
        let Some(track) = self.track.as_ref().map(|track| track.info.clone()) else { return };
        if let Some(section) = section {
            section.wind_down(&audio, fade, section.slowing_style(Style::Wash));
        }
        let guild = self.guild.clone();
        let long = section.is_some_and(|section| section.kind != Kind::Volume);
        if !long && fade == 0.0 {
            if self.may_end(&track.identifier) {
                let length = js::number_to_string(track.length);
                log!("debug", "Player", "Scheduled track end for guild {guild} at {length}ms");
                self.end_stream("finished");
            }
            return;
        }
        let wait = if long { fade * 2.0 + 1500.0 } else { fade + 100.0 };
        let finish = self.after(wait, move |state| {
            if !state.may_end(&track.identifier) {
                return;
            }
            if long {
                log!("debug", "Player", "Safety stop triggered for guild {guild} after long fade-out ramp.");
            } else {
                log!("debug", "Player", "Track end after volume fade for guild {guild}");
            }
            state.end_stream("finished");
        });
        finish.detach();
    }
}
