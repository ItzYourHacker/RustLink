use std::sync::Arc;

use serde_json::{Value, json};

use super::playback::Sought;
use super::{Player, State};
use crate::audio::resource::Resource;
use crate::js;
use crate::log;
use crate::track::number;

const MOST_RECOVERIES: u32 = 3;
const STUCK_MP4: &str = "Playback of MP4 track is stuck";
const MEANINGFUL_ADVANCE_MS: f64 = 2000.0;

enum Stuck {
    Finished,
    Alive,
    Failed(&'static str),
    Recover(f64),
}

impl State {
    fn give_up(&mut self, reason: &str) {
        let threshold = self.setting("playback.trackStuckThresholdMs");
        let event =
            json!({"guildId": self.guild, "track": self.track_json(), "thresholdMs": threshold, "reason": reason});
        self.emit("TrackStuckEvent", event);
        if reason == STUCK_MP4 {
            self.app
                .plugins
                .hook("playing", "onTrackStuck", || json!([self.guild, self.track_json(), threshold, reason]));
        }
        self.stop();
    }

    pub fn announce_silence(&self, limit: i64) {
        let event = json!({
            "guildId": self.guild,
            "track": self.track_json(),
            "reason": "no_stream_data",
            "thresholdMs": limit
        });
        self.emit("TrackStuckEvent", event);
    }

    pub fn is_silent_since(&self, now: i64, limit: i64) -> bool {
        self.last_data_at > 0 && now - self.last_data_at >= limit
    }

    pub(super) fn resume_dropped(&mut self, position: f64) -> bool {
        let Some(track) = self.track.as_ref().map(|track| track.info.clone()) else { return false };
        let ends_here = position >= track.length - self.end_margin();
        if !track.is_seekable || track.is_stream || ends_here || self.recoveries >= MOST_RECOVERIES {
            return false;
        }
        self.recoveries += 1;
        log!(
            "warn",
            "Player",
            "The stream for guild {} dropped at {}/{}ms. Resuming... (attempt {}/{MOST_RECOVERIES})",
            self.guild,
            js::number_to_string(position),
            js::number_to_string(track.length),
            self.recoveries
        );
        self.app.forget_track(&track);
        self.rebase(position);
        self.start_recovery(position, position);
        true
    }

    fn end_margin(&self) -> f64 {
        if self.rate() < 1.0 { 5000.0 } else { 2000.0 }
    }

    fn start_recovery(&mut self, position: f64, from: f64) {
        self.recovering = true;
        self.recovery_position = position;
        if let Some(player) = self.me.upgrade() {
            tokio::spawn(player.recover(from));
        }
    }

    fn judge_stuck(&mut self, position: f64, threshold: f64) -> Stuck {
        let guild = self.guild.clone();
        let info = self.track.as_ref().map(|track| &track.info);
        let ends_early = info.is_some_and(|info| info.length > 0.0 && position < info.length - self.end_margin());
        if self.audio().is_some_and(|audio| audio.is_decoded() && !(audio.is_broken() && ends_early)) {
            log!(
                "debug",
                "Player",
                "Player for guild {guild} is starving but the network stream has finished. Treating as natural trackEnd."
            );
            return Stuck::Finished;
        }
        if js::at(&self.stream, "format") == "mp4" {
            log!(
                "error",
                "Player",
                "Player for guild {guild} is stuck on an MP4 track. Emitting TRACK_STUCK without recovery."
            );
            return Stuck::Failed(STUCK_MP4);
        }
        let Some(track) = self.track.as_ref().map(|track| track.info.clone()) else { return Stuck::Alive };
        if !track.is_seekable {
            let received = self.audio().map(Resource::received_at).unwrap_or_default();
            if received > 0 && ((js::now_ms() - received) as f64) < threshold {
                return Stuck::Alive;
            }
            log!("warn", "Player", "Player for guild {guild} is stuck on a non-seekable track. Stopping track.");
            return Stuck::Failed("Track is not seekable");
        }
        if track.length > 0.0 && position >= track.length - self.end_margin() {
            log!(
                "debug",
                "Player",
                "Player for guild {guild} is near track end ({}/{}ms). Treating as natural finish instead of stuck.",
                js::number_to_string(position),
                js::number_to_string(track.length)
            );
            return Stuck::Finished;
        }
        if self.recoveries >= MOST_RECOVERIES {
            log!(
                "error",
                "Player",
                "Player for guild {guild} exceeded max recovery attempts ({MOST_RECOVERIES}). Stopping track."
            );
            return Stuck::Failed("Max recovery attempts exceeded");
        }
        self.recoveries += 1;
        log!(
            "warn",
            "Player",
            "Player for guild {guild} is stuck. Attempting to recover... (attempt {}/{MOST_RECOVERIES})",
            self.recoveries
        );
        if !track.identifier.is_empty() && !track.source_name.is_empty() {
            self.app.forget_track(&track);
        }
        Stuck::Recover(if track.is_stream { 0.0 } else { self.last_position })
    }

    fn check_progress(&mut self, position: f64) -> Option<bool> {
        let threshold = self.setting("playback.trackStuckThresholdMs").as_f64().unwrap_or_default();
        let expected = threshold > 0.0
            && !self.updating
            && !self.stopping
            && self.is_playing()
            && !self.resuming
            && self.is_connected();
        if !expected {
            return None;
        }
        if self.last_position != position {
            self.stuck_ms = 0.0;
            self.recovering = false;
            return None;
        }
        self.stuck_ms += self.setting("playback.playerUpdateInterval").as_f64().unwrap_or_default();
        if self.stuck_ms < threshold || self.recovering {
            return None;
        }
        self.stuck_ms = 0.0;
        match self.judge_stuck(position, threshold) {
            Stuck::Alive => return Some(true),
            Stuck::Finished => self.end_stream("finished"),
            Stuck::Failed(reason) => self.give_up(reason),
            Stuck::Recover(from) => {
                self.start_recovery(position, from);
                return None;
            }
        }
        Some(false)
    }

    pub fn send_update(&mut self) -> bool {
        if self.connection.is_none()
            || (self.paused && self.pause_timer.is_none())
            || self.status == crate::voice::connection::Status::Destroyed
            || self.destroying
        {
            return false;
        }
        let position = self.position();
        if self.sponsor.is_enabled()
            && self.track.is_some()
            && ((position - self.last_position).abs() > 1000.0 || self.last_position == 0.0)
        {
            log!(
                "debug",
                "Player",
                "[SponsorBlock][{}] Current position: {}ms, Segments: {}, LastSkipped: {}",
                self.guild,
                js::number_to_string(js::round(position)),
                self.sponsor.segments.len(),
                js::to_text(&self.sponsor.last_skipped)
            );
        }
        if let Some(sent) = self.check_progress(position) {
            return sent;
        }
        if position != self.last_position {
            self.last_data_at = js::now_ms();
            if self.recoveries > 0 && position - self.recovery_position >= MEANINGFUL_ADVANCE_MS {
                self.recoveries = 0;
            }
        }
        self.last_position = position;
        self.sync_lyrics(false);
        let settled = self.is_playing() && !self.resuming && !self.recovering && !self.seeking;
        if (settled && self.skip_segment(position)) || self.seeking {
            return true;
        }
        let state: Value = json!({
            "time": js::now_ms(),
            "position": number(position),
            "connected": self.is_connected(),
            "ping": self.ping()
        });
        self.outlet.send(js::stringify(&json!({"op": "playerUpdate", "guildId": self.guild, "state": state})));
        true
    }
}

impl Player {
    async fn recover(self: Arc<Self>, position: f64) {
        let (turn, end) = self.run(|state| (state.turn, state.track.as_ref().and_then(super::Track::end)));
        let sought = self.seek(Some(position), Some(end), true).await;
        self.run(|state| {
            let guild = &state.guild;
            if sought == Sought::Done {
                log!("info", "Player", "Player for guild {guild} recovered successfully.");
            } else if state.turn == turn && sought == Sought::Failed {
                log!("error", "Player", "Player for guild {guild} recovery failed. Stopping track.");
                state.give_up("Recovery attempt failed");
            }
            state.recovering = false;
        });
    }
}
