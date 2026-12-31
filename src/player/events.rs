use serde_json::{Value, json};

use super::{Awaited, Failure, State};
use crate::audio::ducking::{Order, rms};
use crate::js;
use crate::log;
use crate::voice::connection::{After, Event, Status};

const RECONNECT_COOLDOWN_MS: i64 = 5000;
const REPAIR_WINDOW_MS: i64 = 20_000;
const REBUILD_EVERY_MS: i64 = 30_000;
const MOST_REPAIRS: usize = 3;
const OPUS_RATE: u32 = 48_000;
const LONGEST_FRAME: usize = 5760 * 2;

#[derive(Default)]
pub struct Repairs {
    recent: Vec<i64>,
    rebuilt_at: i64,
}

impl Repairs {
    fn record(&mut self, now: i64) -> bool {
        self.recent.retain(|at| now - at < REPAIR_WINDOW_MS);
        self.recent.push(now);
        let gives_up = self.recent.len() >= MOST_REPAIRS && now - self.rebuilt_at > REBUILD_EVERY_MS;
        if gives_up {
            self.recent.clear();
            self.rebuilt_at = now;
        }
        gives_up
    }
}

impl State {
    pub(super) fn on_event(&mut self, event: Event) {
        match event {
            Event::Connection { status, reason, code, close_reason } => {
                self.on_connection(status, reason, code, close_reason);
                if status == Status::Connected && self.connection.as_ref().is_some_and(|voice| voice.is_ready()) {
                    self.wake(&Awaited::Connected);
                }
            }
            Event::Playing(reason) => {
                self.on_playing(reason);
                self.wake(&Awaited::Playing);
            }
            Event::Idle { reason, packets } => self.on_idle(reason, packets),
            Event::Ready => self.on_ready(),
            Event::Failed(reason) => self.on_voice_error(reason),
            Event::Dropped(reason) => self.on_drop(&reason),
            Event::Repairing(reason) => self.on_encryption_repair(&reason),
            Event::Stuck if !self.destroying => {
                log!("warn", "Player", "Voice library detected stuck stream for guild {}", self.guild);
            }
            Event::Stuck => {}
            Event::SpeakStart { user, ssrc } => {
                if let Some(relay) = &mut self.relay {
                    relay.start(&self.app, &self.guild, &user, ssrc);
                }
            }
            Event::Speech { ssrc, frame } => {
                self.hear(ssrc, &frame);
                if let Some(relay) = &mut self.relay {
                    relay.data(&self.app, &self.guild, ssrc, &frame);
                }
            }
            Event::SpeakEnd { user, ssrc } => {
                self.forget_speaker(ssrc);
                if let Some(relay) = &mut self.relay {
                    relay.stop(&self.app, &self.guild, &user, ssrc);
                }
            }
        }
    }

    fn hear(&mut self, ssrc: u32, frame: &[u8]) {
        if self.ducking.is_none() || self.audio().is_none() {
            return;
        }
        let decoder = match self.ducking_decoders.entry(ssrc) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                match opus::Decoder::new(OPUS_RATE, opus::Channels::Stereo) {
                    Ok(decoder) => entry.insert(decoder),
                    Err(reason) => {
                        log!("warn", "Ducking", "Failed to create Opus decoder for RMS ducking: {reason}");
                        return;
                    }
                }
            }
        };
        let mut samples = vec![0; LONGEST_FRAME];
        let Ok(frames) = decoder.decode(frame, &mut samples, false) else { return };
        samples.truncate(frames * 2);
        log!("debug", "Ducking", "[RMS Debug] SSRC {ssrc} - Current RMS: {:.0} (Threshold: 3500)", rms(&samples));
        let order = self.ducking.as_mut().and_then(|ducking| ducking.hear(ssrc, &samples, js::now_ms()));
        self.duck(order);
        self.schedule_unducking();
    }

    fn duck(&self, order: Option<Order>) {
        if let (Some(order), Some(audio)) = (order, self.audio()) {
            audio.fade_to(order.volume, order.duration, &order.curve);
        }
    }

    fn schedule_unducking(&mut self) {
        let deadline = self.ducking.as_ref().and_then(|ducking| ducking.deadline());
        self.ducking_timer = deadline.map(|deadline| {
            self.after((deadline - js::now_ms()) as f64, |state| {
                state.ducking_timer = None;
                let order = state.ducking.as_mut().and_then(|ducking| ducking.expire(js::now_ms()));
                state.duck(order);
                state.schedule_unducking();
            })
        });
    }

    fn forget_speaker(&mut self, ssrc: u32) {
        self.ducking_decoders.remove(&ssrc);
        let order = self.ducking.as_mut().and_then(|ducking| ducking.leave(ssrc));
        self.duck(order);
        self.schedule_unducking();
    }

    pub(super) fn detach_ducking(&mut self) {
        self.ducking_decoders.clear();
        self.ducking_timer = None;
        if let Some(ducking) = &mut self.ducking {
            ducking.detach();
        }
    }

    fn reconnecting(&self) {
        self.emit("PlayerReconnectingEvent", json!({"guildId": self.guild, "voice": self.voice.json()}));
    }

    fn on_connection(
        &mut self,
        status: Status,
        reason: Option<&'static str>,
        code: Option<u16>,
        close_reason: Option<String>,
    ) {
        if self.destroying {
            return;
        }
        let guild = self.guild.clone();
        let before = std::mem::replace(&mut self.status, status);
        let crossed = before != status && (before == Status::Connected || status == Status::Connected);
        if crossed {
            self.stuck_ms = 0.0;
            self.recovery_position = self.position();
            if status == Status::Connected {
                self.last_data_at = js::now_ms();
            }
        }
        match status {
            Status::Connected => {
                log!("info", "Player", "Voice connection established for guild {guild} in session {}", self.session_id);
                self.emit("PlayerConnectedEvent", json!({"guildId": guild, "voice": self.voice.json()}));
                let resumed = self.connection.as_ref().and_then(|voice| voice.idle_reason) == Some("reconnected");
                if self.track.is_some() && self.paused && self.audio().is_some() && !resumed {
                    self.paused = false;
                    if let Some(connection) = &mut self.connection {
                        connection.unpause("reconnected");
                    }
                    log!("debug", "Player", "Unpaused track on reconnection for guild {guild}");
                }
            }
            Status::Connecting => {
                if before != Status::Disconnected || self.audio().is_some() {
                    log!("info", "Player", "Voice connection is reconnecting for guild {guild}");
                    self.reconnecting();
                }
            }
            Status::Disconnected => {
                if reason == Some("reconnect_circuit_breaker") {
                    log!(
                        "error",
                        "Player",
                        "Voice connection circuit breaker triggered for guild {guild}. Too many reconnection attempts."
                    );
                    self.raise(
                        "Voice reconnection circuit breaker triggered",
                        "suspicious",
                        "RECONNECT_CIRCUIT_BREAKER",
                    );
                    self.replace_connection();
                }
                let mut event = json!({});
                if let Some(code) = code {
                    event["code"] = code.into();
                }
                event["reason"] = close_reason.or_else(|| reason.map(str::to_owned)).into();
                event["byRemote"] = true.into();
                self.emit("WebSocketClosedEvent", event);
            }
            Status::Destroyed => log!("warn", "Player", "Voice connection destroyed for guild {guild}"),
        }
        self.send_update();
        if crossed {
            self.stuck_ms = 0.0;
        }
    }

    fn replace_connection(&mut self) {
        let Some(mut connection) = self.connection.take() else { return };
        log!("warn", "Player", "Resetting dead voice connection for guild {}", self.guild);
        let pending = std::mem::take(&mut connection.events);
        connection.destroy();
        self.status = Status::Disconnected;
        self.open_connection();
        if let Some(connection) = &mut self.connection {
            connection.events.extend(pending);
        }
    }

    fn on_ready(&mut self) {
        if self.destroying {
            return;
        }
        if !self.paused
            && let Some(connection) = self.connection.as_mut().filter(|connection| connection.audio.is_some())
        {
            connection.unpause("reconnected");
        }
        if self.track.is_none() || self.audio().is_some() || self.updating {
            return;
        }
        let guild = self.guild.clone();
        log!("debug", "Player", "Voice state updated for guild {guild}, starting pending track.");
        let turn = self.play_mark();
        if let Some(player) = self.me.upgrade() {
            tokio::spawn(async move {
                if let Err(failure) = player.start_playback(0.0, turn).await {
                    let reason = failure.message;
                    log!(
                        "error",
                        "Player",
                        "Failed to start pending track during voice update for guild {guild}: Error: {reason}"
                    );
                }
            });
        }
    }

    fn on_playing(&mut self, reason: &'static str) {
        if self.destroying {
            return;
        }
        log!(
            "debug",
            "Player",
            "Player state change for guild {} in session {}: playing (reason: {reason})",
            self.guild,
            self.session_id
        );
        let expected = matches!(reason, "requested" | "reconnected" | "unpaused") || self.start_fade_pending;
        if self.track.is_none() || self.seeking || !expected {
            return;
        }
        let was_resuming = std::mem::take(&mut self.resuming);
        self.paused = false;
        self.last_data_at = js::now_ms();
        if was_resuming {
            let position = self.paused_at.take().unwrap_or_else(|| self.position());
            self.schedule_end(position);
            return;
        }
        if reason != "reconnected" {
            self.base_packets = self.packets().unwrap_or_default();
        }
        self.fade_in();
        self.announce_start();
    }

    fn on_idle(&mut self, reason: &'static str, packets: u64) {
        if self.destroying {
            return;
        }
        let guild = self.guild.clone();
        log!(
            "debug",
            "Player",
            "Player state change for guild {guild} in session {}: idle (reason: {reason})",
            self.session_id
        );
        if reason == "stuck" {
            log!("warn", "Player", "Track became stuck for guild {guild}. Triggering immediate recovery.");
            self.stuck_ms = self.setting("playback.trackStuckThresholdMs").as_f64().unwrap_or_default() + 1.0;
            self.send_update();
            return;
        }
        if self.updating {
            if reason != "stopped" {
                log!(
                    "debug",
                    "Player",
                    "Ignoring idle event during track replacement for guild {guild}. Reason: {reason}"
                );
                return;
            }
            log!("debug", "Player", "Processing stop completion during track update for guild {guild}");
        }
        match reason {
            "stopped" | "finished" | "loadFailed" if self.track.is_some() => self.on_track_over(reason, packets),
            "dropped" if self.track.is_some() => {
                if self.seeking || !self.resume_dropped(self.position_after(packets, self.rate())) {
                    self.on_track_over("finished", packets);
                }
            }
            "paused" | "requested" => self.paused = true,
            "reconnecting" => {
                log!("info", "Player", "Voice library reports reconnecting for guild {guild}");
                self.reconnecting();
            }
            _ => {}
        }
    }

    fn on_track_over(&mut self, reason: &'static str, packets: u64) {
        if reason == "finished"
            && let Some(next) = self.next.take_if(|_| self.next_resource.is_some())
            && let Some(resource) = self.next_resource.take()
        {
            self.emit_end("gapless");
            self.change_track(next);
            self.stream = std::mem::take(&mut self.next_stream);
            self.rebase(0.0);
            self.schedule_end(0.0);
            self.load_sponsor_segments();
            if let Some(old) = self.resource.replace(resource.clone()) {
                old.destroy();
            }
            if let Some(connection) = &mut self.connection {
                connection.play(resource);
            }
            return;
        }
        let guild = &self.guild;
        if (self.updating || self.seeking) && reason == "finished" {
            log!(
                "debug",
                "Player",
                "Ignoring spurious idle/finished event during track replacement/seek for guild {guild}."
            );
            if self.seeking {
                self.rebase(self.position_after(packets, self.rate()));
            }
            return;
        }
        let position = js::number_to_string(self.position_after(packets, self.rate()));
        log!("debug", "Player", "Track ended for guild {guild}. Reason: {reason}. Current position: {position}");
        self.cleanup("track-end");
        self.emit_end(reason);
        self.reset_track();
        self.base_packets = packets;
    }

    fn on_encryption_repair(&mut self, reason: &str) {
        let guild = self.guild.clone();
        log!(
            "warn",
            "Player",
            "Voice connection error for guild {guild} in session {}: Error: {reason}",
            self.session_id
        );
        if !self.destroying && self.repairs.record(js::now_ms()) {
            log!("warn", "Player", "DAVE did not recover for guild {guild}; rebuilding the voice connection.");
            self.replace_connection();
            self.connect_voice(false, true);
        }
    }

    fn on_voice_error(&mut self, reason: String) {
        self.log_voice_error(&reason);
        if self.destroying {
            return;
        }
        if self.connection.as_ref().and_then(|connection| connection.idle_reason) == Some("reconnecting") {
            self.log_deferred();
            return;
        }
        self.on_error(&Failure::from(reason));
    }

    fn on_drop(&self, reason: &str) {
        self.log_voice_error(reason);
        if !self.destroying {
            self.log_deferred();
        }
    }

    fn log_voice_error(&self, reason: &str) {
        log!(
            "error",
            "Player",
            "Voice connection error for guild {} in session {}: Error: {reason}",
            self.guild,
            self.session_id
        );
    }

    fn log_deferred(&self) {
        log!(
            "warn",
            "Player",
            "Voice connection error for guild {} is a recoverable reconnection (playerState.reason=reconnecting). Deferring to library.",
            self.guild
        );
    }

    fn raise(&self, message: &str, severity: &str, cause: &str) {
        let exception = json!({"message": message, "severity": severity, "cause": cause});
        let hooked = exception.clone();
        self.emit("TrackExceptionEvent", json!({"track": self.track_json(), "exception": exception}));
        self.app.plugins.hook("playing", "onTrackException", || json!([self.guild, self.track_json(), hooked]));
    }

    pub(super) fn on_error(&mut self, failure: &Failure) {
        if self.destroying || self.track.is_none() {
            return;
        }
        let (guild, message) = (self.guild.clone(), failure.message.as_str());
        log!("debug", "Player", "Handling player error for guild {guild}: {message}");
        if message.contains("ECONNRESET") {
            let now = js::now_ms();
            if now - self.last_manual_reconnect < RECONNECT_COOLDOWN_MS {
                log!(
                    "warn",
                    "Player",
                    "Voice connection reset for guild {guild}. Manual reconnect on cooldown. Relying on library."
                );
            } else {
                self.last_manual_reconnect = now;
                log!("warn", "Player", "Voice connection reset for guild {guild}. Attempting to manually reconnect.");
                self.connect_voice(false, true);
            }
            self.raise(message, "suspicious", "VOICE_CONNECTION_RESET");
            return;
        }
        let (severity, cause) = if failure.cause == Some("VOICE_CONNECTION_TIMEOUT")
            || message == "Voice connection timed out"
        {
            log!("warn", "Player", "Voice connection timed out for guild {guild}. Stopping this playback attempt.");
            ("suspicious", String::from("VOICE_CONNECTION_TIMEOUT"))
        } else if failure.cause == Some("VOICE_STATE_TIMEOUT") {
            log!("warn", "Player", "Voice playback state timed out for guild {guild}. Stopping this playback attempt.");
            ("suspicious", String::from("VOICE_STATE_TIMEOUT"))
        } else if ["stream", "timeout", "timed out"].iter().any(|word| message.contains(word)) {
            log!("warn", "Player", "Stream error detected for guild {guild}. Stopping playback.");
            ("common", String::from("STREAM_ERROR"))
        } else {
            log!("error", "Player", "Unhandled player error for guild {guild}: Error: {message}");
            ("fault", format!("Error: {message}"))
        };
        self.raise(message, severity, &cause);
        self.emit_end("loadFailed");
        self.stop();
    }

    pub(super) fn emit_end(&mut self, reason: &str) {
        let track = self.shown.clone().unwrap_or_else(|| self.track_json());
        self.emit("TrackEndEvent", json!({"track": track, "reason": reason}));
        self.app.plugins.hook("playing", "onTrackEnd", || json!([self.guild, track, reason]));
        self.clear_finished_mixes();
    }

    pub(super) fn connect_voice(&mut self, changed: bool, force: bool) {
        let guild = self.guild.clone();
        let Some((session, token, endpoint)) = self.voice.complete() else {
            log!("warn", "Player", "Incomplete voice update for guild {guild}. Missing sessionId, token, or endpoint.");
            return;
        };
        let has_server = self.connection.as_ref().is_some_and(|connection| connection.has_server());
        let dead = !has_server || matches!(self.status, Status::Disconnected | Status::Destroyed);
        if !changed && !force && !dead {
            log!("debug", "Player", "Voice state for guild {guild} is unchanged. Skipping update.");
            return;
        }
        if dead && self.connection.is_some() {
            let status = match self.status {
                Status::Disconnected => "disconnected",
                Status::Connecting => "connecting",
                Status::Connected => "connected",
                Status::Destroyed => "destroyed",
            };
            log!(
                "warn",
                "Player",
                "Voice connection is down for guild {guild} (status: {status}). Re-supplying voice state and reconnecting."
            );
        } else {
            log!("debug", "Player", "Updating voice state for guild {guild}");
        }
        self.open_connection();
        let channel = self.voice.channel.clone();
        if let Some(connection) = &mut self.connection {
            connection.update_state(&session, channel.as_deref());
            connection.update_server(&token, &endpoint, channel.as_deref(), force);
            connection.connect(After::VoiceUpdate, false);
        }
    }

    fn announce_start(&self) {
        let Some(player) = self.me.upgrade() else { return };
        tokio::spawn(async move { player.announce_start().await });
    }
}

pub(super) fn eternalbox(track: &Value) -> Value {
    let (info, plugin) = (js::at(track, "info"), js::at(track, "pluginInfo"));
    let or_null = |value: &Value| if js::truthy(value) { value.clone() } else { Value::Null };
    let field = |name: &str| or_null(js::at(plugin, name));
    let page = js::at(info, "uri");
    let spotify =
        Some(or_null(js::at(plugin, "spotify.url"))).filter(|url| !url.is_null()).unwrap_or_else(|| or_null(page));
    json!({
        "id": js::at(info, "identifier"),
        "service": field("service"),
        "analysisSummary": field("analysisSummary"),
        "spotify": field("spotify"),
        "links": {
            "jukeboxPage": page,
            "analysisUrl": field("analysisUrl"),
            "streamUrl": field("streamUrl"),
            "ogAudioSource": field("ogAudioSource"),
            "spotifyUrl": spotify
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_quick_repairs_rebuild_the_connection_once() {
        let mut repairs = Repairs::default();
        let start = 1_000_000;
        let decided = [0, 25_000, 30_000, 31_000, 32_000, 33_000, 34_000, 62_000, 63_000, 64_000]
            .map(|at| repairs.record(start + at));
        assert_eq!(decided, [false, false, false, true, false, false, false, false, false, true]);
    }
}
