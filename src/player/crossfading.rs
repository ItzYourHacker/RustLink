use std::sync::Arc;

use serde_json::{Value, json};

use super::{Player, State, Timer, Track};
use crate::audio::decode::Window;
use crate::audio::input::Feed;
use crate::audio::resource::{Raw, buffered};
use crate::js;
use crate::log;
use crate::plugins::sound::Sound;

const AFTER_SEEK_MS: f64 = 15_000.0;
const LONGEST_MS: f64 = 30_000.0;
const LONGEST_LEAD_MS: f64 = 10_000.0;
const RETRY_MS: f64 = 20.0;
const LONGEST_NAP_MS: f64 = 250.0;

#[derive(Default)]
pub struct Crossfading {
    queued: bool,
    prepared: bool,
    token: u64,
    timer: Option<Timer>,
    safety: f64,
    base: f64,
    consumed: f64,
}

struct Config {
    duration: f64,
    buffer: f64,
}

impl Config {
    fn read(config: &Value) -> Option<Self> {
        let number = |name: &str| Some(js::to_number(js::at(config, name))).filter(|number| number.is_finite());
        let duration = number("duration").filter(|duration| *duration > 0.0)?;
        if js::at(config, "enabled") != &Value::Bool(true) {
            return None;
        }
        let duration = js::round(duration).min(LONGEST_MS);
        let given = |name: &str, usual: f64| js::round(number(name).filter(|number| *number != 0.0).unwrap_or(usual));
        let least = given("minBufferMs", 250.0).min(duration).max(20.0);
        let buffer = given("bufferMs", 0.0);
        let usual = match js::at(config, "mode").as_str() {
            Some("stream") => least,
            _ => (duration + duration.min(4000.0)).min(LONGEST_MS),
        };
        Some(Self { duration, buffer: least.max(if buffer > 0.0 { buffer } else { usual }) })
    }

    fn buffer(&self, safety: f64) -> f64 {
        self.buffer.max((self.duration * 2.0 + 4000.0).min(16_000.0)).max(safety).min(LONGEST_MS)
    }
}

fn selection_window(duration: f64) -> f64 {
    (duration * 4.2).clamp(6000.0, 21_000.0)
}

impl State {
    pub(super) fn raw(&self, feed: Feed, kind: String) -> Raw {
        Raw {
            sound: Sound::open(&self.app),
            feed,
            kind,
            quality: self.quality(),
            window: Window::default(),
            volume: 1.0,
            normalize: false,
            filters: json!({}),
        }
    }

    fn crossfade_config(&self) -> Option<Config> {
        Config::read(&self.crossfade)
    }

    pub(super) fn crossfades(&self) -> bool {
        self.crossfade_config().is_some()
    }

    pub(super) fn is_crossfade_queued(&self) -> bool {
        self.crossfading.queued
    }

    pub(super) fn mark_consumed(&mut self, position: f64, consumed: f64) {
        self.crossfading.base = position.max(0.0);
        self.crossfading.consumed = consumed;
    }

    fn lead(&self, position: f64) -> f64 {
        let Some(audio) = self.audio() else { return 0.0 };
        let decoded = (audio.consumed_ms() - self.crossfading.consumed).max(0.0);
        let played = (position - self.crossfading.base).max(0.0);
        (decoded - played).clamp(0.0, LONGEST_LEAD_MS)
    }

    pub(super) fn forget_crossfade(&mut self, keep_track: bool) {
        self.unprepare_crossfade();
        self.crossfading.queued &= keep_track && self.next.is_some();
    }

    fn unprepare_crossfade(&mut self) {
        self.crossfading.timer = None;
        self.crossfading.token += 1;
        if let Some(audio) = self.audio() {
            audio.clear_crossfade();
        }
        if self.crossfading.queued {
            self.crossfading.prepared = false;
            self.next_stream = Value::Null;
        }
    }

    pub(super) fn reset_crossfade(&mut self) {
        self.forget_crossfade(false);
        self.crossfading.safety = 0.0;
    }

    pub(super) fn pause_crossfade(&mut self) {
        self.crossfading.timer = None;
        if self.crossfading.queued && !self.audio().is_some_and(|audio| audio.is_crossfading()) {
            self.unprepare_crossfade();
        }
    }

    pub(super) fn queue_crossfade(&mut self, track: &Track) -> bool {
        let fits = self.crossfades()
            && !track.info.is_stream
            && self.audio().is_some()
            && self.track.as_ref().is_some_and(|track| !track.info.is_stream && track.length() > 0.0);
        if fits {
            self.crossfading.token += 1;
            self.next = Some(track.clone());
            self.crossfading.queued = true;
            self.end_timer = None;
            self.prepare_crossfade();
        }
        fits
    }

    pub(super) fn crossfade_after_seek(&mut self, position: f64) {
        if self.crossfading.queued {
            self.crossfading.safety = AFTER_SEEK_MS;
            self.reschedule_crossfade(Some(position));
        }
    }

    pub(super) fn reschedule_crossfade(&mut self, position: Option<f64>) {
        if !self.crossfading.queued {
            return;
        }
        self.end_timer = None;
        if self.audio().is_some_and(|audio| audio.is_crossfading()) {
            return;
        }
        if self.crossfading.prepared {
            self.schedule_crossfade(position);
        } else {
            self.prepare_crossfade();
        }
    }

    fn prepare_crossfade(&mut self) {
        let playing = self.audio().is_some() && self.track.as_ref().is_some_and(|track| track.length() > 0.0);
        let Some(next) = self.next.clone().filter(|_| playing && !self.paused && self.crossfades()) else { return };
        let guild = &self.guild;
        log!("debug", "Crossfade", "Preparing next track for guild {guild} (early warm-up)");
        let Some(player) = self.me.upgrade() else { return };
        let token = self.crossfading.token;
        self.crossfading.timer = Some(Timer::of(&tokio::spawn(async move {
            player.attach_crossfade(token, next).await;
        })));
    }

    fn schedule_crossfade(&mut self, position: Option<f64>) {
        self.crossfading.timer = None;
        let Some(config) = self.crossfade_config().filter(|_| !self.paused) else { return };
        let Some(total) = self.track.as_ref().filter(|track| !track.info.is_stream).map(Track::length) else { return };
        let position = position.unwrap_or_else(|| self.position());
        let duration = config.duration.min((total - position).max(1.0));
        let window = duration + selection_window(duration);
        let delay = (total - position - window - self.lead(position)) / self.rate().max(0.01);
        self.crossfading.timer = Some(self.after(delay, move |state| state.start_crossfade(total, window)));
    }

    fn start_crossfade(&mut self, total: f64, window: f64) {
        self.crossfading.timer = None;
        let Some(audio) = self.current_audio().filter(|_| !self.paused) else { return };
        let position = self.position();
        let lead = self.lead(position);
        let remaining = ((total - position).max(1.0) - lead).max(1.0);
        let guild = &self.guild;
        let nap = if remaining - window > RETRY_MS {
            ((remaining - window) / audio.rate().max(0.01)).min(LONGEST_NAP_MS)
        } else if audio.start_crossfade(remaining) {
            log!(
                "debug",
                "Crossfade",
                "Armed musical selection window for guild {guild} with {}ms remaining and {}ms pipeline lead",
                js::round(remaining),
                js::round(lead)
            );
            return;
        } else if remaining <= RETRY_MS {
            log!("debug", "Crossfade", "Next track was not ready at the transition point for guild {guild}");
            return;
        } else {
            RETRY_MS
        };
        self.crossfading.timer = Some(self.after(nap, move |state| state.start_crossfade(total, window)));
    }

    fn complete_crossfade(&mut self, token: u64, consumed: f64) -> bool {
        if token != self.crossfading.token || !self.crossfading.prepared || self.track.is_none() {
            return false;
        }
        let Some(next) = self.next.take() else { return false };
        let previous = self.track.as_ref().map(|track| track.info.identifier.clone()).unwrap_or_default();
        self.emit_end("crossfading");
        let promoted = next.info.identifier.clone();
        self.change_track(next);
        self.stream = std::mem::take(&mut self.next_stream);
        self.crossfading.timer = None;
        self.crossfading.queued = false;
        self.crossfading.prepared = false;
        self.crossfading.safety = 0.0;
        let decoded = self.audio().map(|audio| audio.consumed_ms()).unwrap_or_default();
        self.mark_consumed(consumed, decoded);
        self.rebase(consumed);
        self.load_sponsor_segments();
        log!("info", "Crossfade", "Transitioned {previous} to {promoted} for guild {}", self.guild);
        self.schedule_end(consumed);
        true
    }

    pub fn set_crossfade(&mut self, crossfade: Value) {
        log!("debug", "Player", "[Action: setCrossfade] Method invoked for guild {}", self.guild);
        self.crossfade = crossfade;
        self.crossfading.timer = None;
        if self.crossfading.queued && !self.crossfades() {
            self.clear_next();
            self.schedule_end(self.position());
        } else {
            self.reschedule_crossfade(None);
        }
    }
}

impl Player {
    async fn attach_crossfade(&self, token: u64, track: Track) {
        let guild = &self.guild;
        let identifier = &track.info.identifier;
        let current = || self.run(|state| state.crossfading.token == token);
        if !current() {
            return;
        }
        log!("debug", "Crossfade", "Preparing {identifier} for guild {guild}");
        let attempt = async {
            let mut data = self.find_stream(&track.info, false).await?;
            if js::truthy(js::at(&data, "exception")) || !current() {
                return Ok(());
            }
            let (stream, kind) = self.stream(&track.info, &data, Some(0.0)).await?;
            data["trackInfo"] = js::at(&track.json, "info").clone();
            self.run(|state| {
                let Some(config) = state.crossfade_config().filter(|_| state.crossfading.token == token) else {
                    return Ok(());
                };
                let Some(audio) = state.current_audio() else { return Ok(()) };
                let incoming = buffered(state.raw(stream.feed, kind), config.buffer(state.crossfading.safety))?;
                if !audio.prepare_crossfade(&incoming, token) {
                    incoming.close();
                    return Ok(());
                }
                state.crossfading.prepared = true;
                state.next_stream = data;
                log!("debug", "Crossfade", "Attached {identifier} to the PCM bridge for guild {guild}");
                state.schedule_crossfade(None);
                Ok(())
            })
        };
        let result: Result<(), super::Failure> = attempt.await;
        if let Err(failure) = result {
            log!("error", "Crossfade", "Early crossfade preload failed for guild {guild}: {}", failure.message);
        }
    }

    pub fn finish_crossfade(self: &Arc<Self>, token: u64, consumed: f64) {
        if self.run(|state| state.complete_crossfade(token, consumed)) {
            let player = Arc::clone(self);
            tokio::spawn(async move { player.announce_start().await });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(config: Value) -> Option<(f64, f64)> {
        Config::read(&config).map(|config| (config.duration, config.buffer))
    }

    #[test]
    fn settings_have_sensible_limits() {
        assert_eq!(read(json!({"enabled": false, "duration": 5000})), None);
        assert_eq!(read(json!({"enabled": true, "duration": 0})), None);
        assert_eq!(read(json!({"enabled": true, "duration": 5000})), Some((5000.0, 9000.0)));
        assert_eq!(read(json!({"enabled": true, "duration": 90000})), Some((30_000.0, 30_000.0)));
        assert_eq!(read(json!({"enabled": true, "duration": 5000, "mode": "stream"})), Some((5000.0, 250.0)));
        assert_eq!(read(json!({"enabled": true, "duration": 100, "bufferMs": 5})), Some((100.0, 100.0)));
    }
}
