use std::sync::Arc;

use serde_json::{Value, json};

use super::endings::Urgency;
use super::playback::RANGED_SEEK;
use super::{Player, State, Track, ducking_config};
use crate::audio::ducking::Ducking;
use crate::audio::resource::Resource;
use crate::js;
use crate::log;
use crate::track::number;
use crate::voice::connection::Status;

const NO_SEEK_BELOW_MS: f64 = 2000.0;

#[derive(Clone, Copy)]
pub(super) struct Turn {
    song: u64,
    pub seek: Option<u64>,
}

pub struct Play {
    pub track: Track,
    pub no_replace: bool,
    pub start: Option<f64>,
}

pub struct VoiceUpdate {
    pub session: String,
    pub token: String,
    pub endpoint: String,
    pub channel: Option<String>,
}

fn change(current: &mut Option<String>, wanted: String) -> bool {
    if current.as_ref() == Some(&wanted) {
        return false;
    }
    *current = Some(wanted);
    true
}

impl Player {
    pub fn play(self: &Arc<Self>, play: Play) -> bool {
        let guild = &self.guild;
        let identifier = play.track.info.identifier.clone();
        log!("debug", "Player", "[Action: play] Method invoked for guild {guild} with track {identifier}");
        let start = self.run(|state| {
            state.updating = true;
            let decision = state.accept_play(play);
            if !matches!(decision, Decision::Start(..)) {
                state.updating = false;
            }
            decision
        });
        match start {
            Decision::Refused => false,
            Decision::Kept => true,
            Decision::Start(position, turn) => {
                let player = Arc::clone(self);
                tokio::spawn(async move {
                    if let Err(failure) = player.start_playback(position, turn).await {
                        player.fail(turn, &failure);
                    }
                    player.run(|state| {
                        if state.is_current(turn) || state.track.is_none() {
                            state.updating = false;
                        }
                    });
                });
                true
            }
        }
    }
}

enum Decision {
    Refused,
    Kept,
    Start(f64, Turn),
}

impl State {
    fn accept_play(&mut self, play: Play) -> Decision {
        let guild = self.guild.clone();
        let identifier = play.track.info.identifier.clone();
        if self.destroying {
            log!("debug", "Player", "play() aborted for guild {guild} because player is destroying");
            return Decision::Refused;
        }
        log!("debug", "Player", "play() called for guild {guild}");
        let active = self.audio().is_some();
        if active && self.track.as_ref().is_some_and(|track| track.same(&play.track)) {
            log!("info", "Player", "play() for guild {guild} adopted (already playing/transitioning {identifier})");
            return Decision::Kept;
        }
        if play.no_replace && active && self.track.is_some() {
            log!("debug", "Player", "play() aborted for guild {guild} due to noReplace=true and player is active");
            return Decision::Refused;
        }
        if self.track.is_some() {
            self.emit_end("replaced");
            self.cleanup("track-replaced");
        }
        self.last_data_at = 0;
        self.shown = None;
        self.seeking = false;
        self.change_track(play.track);
        self.reset_fades();
        if self.voice.endpoint.as_deref().unwrap_or_default().is_empty()
            || self.voice.token.as_deref().unwrap_or_default().is_empty()
        {
            log!(
                "debug",
                "Player",
                "No voice state for guild {guild}, track is enqueued and will play when voice state is provided."
            );
            return Decision::Kept;
        }
        Decision::Start(play.start.unwrap_or_default(), self.play_mark())
    }

    pub(super) fn play_mark(&self) -> Turn {
        Turn { song: self.turn, seek: None }
    }

    fn seek_mark(&self) -> Turn {
        Turn { song: self.turn, seek: Some(self.seek_turn) }
    }

    pub(super) fn is_current(&self, turn: Turn) -> bool {
        turn.song == self.turn && turn.seek.is_none_or(|seek| seek == self.seek_turn)
    }

    pub(super) fn change_track(&mut self, track: Track) {
        self.turn += 1;
        self.track = Some(track);
    }

    pub(super) fn accept_seek(&mut self, position: Option<f64>) -> Option<(f64, Turn)> {
        let guild = self.guild.clone();
        let Some(track) = self.track.as_ref().filter(|_| !self.destroying) else {
            log!(
                "debug",
                "Player",
                "[Action: seek] Aborted for guild {guild}: destroying={}, hasTrack={}",
                self.destroying,
                self.track.is_some()
            );
            return None;
        };
        if !track.info.is_seekable && !track.info.is_stream {
            return None;
        }
        let target = position.unwrap_or_else(|| self.position());
        if target == 0.0 && !self.recovering && self.position() < NO_SEEK_BELOW_MS {
            log!("debug", "Player", "Ignoring seek to 0 as track has just started.");
            return None;
        }
        if target < 0.0 || (track.info.length > 0.0 && target > track.info.length) {
            return None;
        }
        self.seeking = true;
        self.seek_turn += 1;
        Some((target, self.seek_mark()))
    }

    pub(super) fn after_seek(&mut self, position: f64, from: f64) {
        let event = json!({"position": number(position), "duration": number(position - from)});
        self.emit("SeekEvent", event);
        self.lyrics_timer = None;
        if self.lyrics_subscribed {
            self.find_lyrics_line();
        }
        self.fade_after_seek();
        if !self.paused {
            self.schedule_end(position);
        }
        self.crossfade_after_seek(position);
        self.analyze_ending(Urgency::Soon);
    }

    pub(super) fn cleanup(&mut self, context: &str) {
        self.forget_crossfade(context == RANGED_SEEK);
        log!("debug", "Player", "[Cleanup] Triggering stream cleanup for guild {}. Context: {context}", self.guild);
        self.detach_ducking();
        let playing = self.connection.as_mut().and_then(|connection| connection.audio.take());
        for resource in [self.resource.take(), playing].into_iter().flatten() {
            resource.destroy();
        }
    }

    pub(super) fn drop_next(&mut self) {
        self.queue_turn += 1;
        if let Some(resource) = self.next_resource.take() {
            resource.destroy();
        }
        if self.is_crossfade_queued() {
            self.forget_crossfade(false);
        }
        self.next = None;
        self.next_stream = Value::Null;
    }

    pub(super) fn reset_track(&mut self) {
        self.stopping = false;
        self.reset_crossfade();
        if self.next_resource.is_some() {
            self.drop_next();
        }
        self.turn += 1;
        self.track = None;
        self.shown = None;
        self.paused = false;
        self.paused_at = None;
        self.last_data_at = 0;
        self.stream = Value::Null;
        self.sponsor.segments.clear();
        self.lyrics = None;
        self.lyrics_index = None;
        self.lyrics_timer = None;
        self.reset_fades();
        self.close_mixer();
        self.rebase(0.0);
    }

    pub fn stop(&mut self) -> bool {
        let guild = self.guild.clone();
        log!("debug", "Player", "[Action: stop] Executing stop for guild {guild}");
        if self.destroying || self.track.is_none() {
            log!(
                "debug",
                "Player",
                "[Action: stop] Aborted for guild {guild}: destroying={}, hasTrack={}",
                self.destroying,
                self.track.is_some()
            );
            self.updating = false;
            return false;
        }
        self.updating = true;
        if self.next_resource.is_some() || self.is_crossfade_queued() {
            self.drop_next();
        }
        if self.audio().is_some() && self.status != Status::Destroyed {
            self.stopping = true;
            if !self.fade_out_and_stop() {
                self.stopping = false;
                self.end_stream("stopped");
            }
        } else {
            self.emit_end("stopped");
            self.reset_track();
        }
        self.updating = false;
        true
    }

    pub(super) fn end_stream(&mut self, reason: &'static str) {
        if let Some(connection) = &mut self.connection {
            connection.stop(reason);
        }
        self.settle();
    }

    pub fn clear_next(&mut self) -> bool {
        log!("debug", "Player", "[Action: clearNextTrack] Method invoked for guild {}", self.guild);
        if !self.destroying {
            self.drop_next();
        }
        !self.destroying
    }

    pub fn pause(&mut self, pause: bool) -> bool {
        let guild = self.guild.clone();
        log!("debug", "Player", "[Action: pause] Method invoked for guild {guild} with target: {pause}");
        if self.destroying || self.paused == pause {
            log!(
                "debug",
                "Player",
                "[Action: pause] Aborted for guild {guild}: destroying={}, alreadyPaused={}",
                self.destroying,
                self.paused == pause
            );
            return false;
        }
        log!("debug", "Player", "Setting pause to {pause} for guild {guild}");
        self.paused = pause;
        if pause {
            self.paused_at = Some(self.position());
            self.pause_crossfade();
            self.end_timer = None;
            if !self.fade_out_and_pause()
                && let Some(connection) = &mut self.connection
            {
                connection.pause("requested");
            }
        } else {
            self.resuming = true;
            self.fade_after_resume();
            if let Some(connection) = self.connection.as_mut().filter(|connection| connection.audio.is_some()) {
                connection.unpause("requested");
            }
            self.reschedule_crossfade(self.paused_at);
        }
        self.emit("PauseEvent", json!({"paused": self.paused}));
        true
    }

    pub fn set_volume(&mut self, level: f64) -> bool {
        let guild = self.guild.clone();
        let shown = js::number_to_string(level);
        log!("debug", "Player", "[Action: volume] Method invoked for guild {guild} with target: {shown}");
        if self.destroying {
            log!("debug", "Player", "[Action: volume] Aborted for guild {guild}: player is destroying");
            return false;
        }
        log!("debug", "Player", "Setting volume to {shown} for guild {guild}");
        self.volume = level.clamp(0.0, 1000.0);
        for resource in self.audio().into_iter().chain(&self.next_resource) {
            resource.set_volume(self.volume / 100.0);
        }
        self.emit("VolumeChangedEvent", json!({"volume": number(self.volume)}));
        true
    }

    pub fn set_fading(&mut self, fading: Value) {
        log!("debug", "Player", "[Action: setFading] Method invoked for guild {}", self.guild);
        self.fading = fading;
    }

    pub fn set_normalizer(&mut self, enabled: bool) {
        log!("debug", "Player", "[Action: setLoudnessNormalizer] Method invoked for guild {} to {enabled}", self.guild);
        self.normalize = enabled;
        if let Some(audio) = self.audio() {
            audio.set_normalizer(enabled);
        }
    }

    pub fn set_ducking(&mut self, enabled: bool) {
        log!("debug", "Player", "[Action: setDucking] Method invoked for guild {} to {enabled}", self.guild);
        if !enabled {
            self.detach_ducking();
            self.ducking = None;
            return;
        }
        let mut config = ducking_config(&self.app, &self.fading);
        config.enabled = true;
        match &mut self.ducking {
            Some(ducking) => drop(ducking.update(config)),
            None => self.ducking = Some(Ducking::new(config)),
        }
    }

    pub fn update_voice(&mut self, update: VoiceUpdate) {
        log!("debug", "Player", "[Action: updateVoice] Method invoked for guild {} with force=false", self.guild);
        if self.destroying {
            return;
        }
        let mut changed = change(&mut self.voice.session, update.session);
        changed |= change(&mut self.voice.token, update.token);
        changed |= change(&mut self.voice.endpoint, update.endpoint);
        if let Some(channel) = update.channel {
            changed |= change(&mut self.voice.channel, channel);
        }
        self.connect_voice(changed, false);
    }

    pub fn destroy(&mut self, announce: bool) {
        log!("debug", "Player", "[Action: destroy] Method invoked for guild {} with emitClose={announce}", self.guild);
        if self.destroying {
            return;
        }
        self.destroying = true;
        self.cleanup("destroy");
        if let Some(mut connection) = self.connection.take() {
            connection.destroy();
        }
        self.ducking = None;
        if let Some(relay) = &mut self.relay {
            relay.close();
        }
        if announce {
            let event = json!({"code": 1000, "reason": "destroyed by client", "byRemote": false});
            self.emit("WebSocketClosedEvent", event);
        }
        self.emit("PlayerDestroyedEvent", json!({"guildId": self.guild}));
        self.drop_next();
        self.reset_track();
        self.status = Status::Destroyed;
        self.waiters.clear();
    }

    pub(super) fn current_audio(&self) -> Option<Resource> {
        self.audio().cloned()
    }
}
