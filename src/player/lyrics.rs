use serde_json::{Value, json};

use super::{FRAME_MS, Player, State};
use crate::js;
use crate::log;
use crate::track::number;

const EARLY_MS: f64 = -15.0;
const LARGE_DRIFT_MS: f64 = 100.0;
const SKIPPED_AFTER_MS: f64 = 60.0;

fn payload(source: &str, found: &Value) -> Value {
    let lines = js::at(found, "lines").as_array().map(Vec::as_slice).unwrap_or_default();
    let time = |line: &Value| js::at(line, "time").as_f64().unwrap_or_default();
    let shown: Vec<Value> = lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let own = js::at(line, "duration").as_f64().unwrap_or_default();
            let gap = lines.get(index + 1).map(|next| time(next) - time(line));
            let words = Some(js::at(line, "words")).filter(|words| js::truthy(words));
            json!({
                "timestamp": js::at(line, "time"),
                "duration": number(gap.filter(|_| own == 0.0).unwrap_or(own)),
                "line": js::at(line, "text"),
                "words": words.cloned().unwrap_or_else(|| json!([])),
                "plugin": {}
            })
        })
        .collect();
    let text: Vec<&str> = lines.iter().map(|line| js::at(line, "text").as_str().unwrap_or_default()).collect();
    json!({
        "sourceName": source,
        "provider": js::at(found, "provider"),
        "text": text.join("\n"),
        "lines": shown,
        "plugin": {}
    })
}

impl Player {
    pub(super) async fn load_lyrics(&self) {
        let Some((track, skip, turn)) =
            self.run(|state| Some((state.track.clone()?, state.skip_track_source, state.turn)))
        else {
            return;
        };
        let found = self.app.lyrics.load(&self.app, &track.info, None, skip).await;
        if self.run(|state| state.turn != turn) {
            return;
        }
        match found {
            Ok(found) if js::at(&found, "loadType") == "lyrics" => self.run(|state| {
                let lyrics = payload(&track.info.source_name, js::at(&found, "data"));
                state.emit("LyricsFoundEvent", json!({"lyrics": lyrics}));
                state.lyrics = Some(lyrics);
                state.lyrics_index = None;
                state.find_lyrics_line();
            }),
            Ok(_) => self.run(|state| {
                state.lyrics = None;
                state.emit("LyricsNotFoundEvent", Value::Null);
            }),
            Err(reason) => {
                log!("warn", "Lyrics", "Failed to load lyrics for guild {}: {reason} ", self.guild);
            }
        }
    }
}

impl State {
    fn lyrics_lines(&self) -> &[Value] {
        self.lyrics
            .as_ref()
            .and_then(|lyrics| js::at(lyrics, "lines").as_array())
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    fn line_time(&self, index: usize) -> Option<f64> {
        self.lyrics_lines().get(index).map(|line| js::at(line, "timestamp").as_f64().unwrap_or_default())
    }

    fn lyrics_position(&self) -> f64 {
        let packets = self.packets().unwrap_or(self.base_packets).saturating_sub(self.base_packets);
        self.base_position + packets as f64 * FRAME_MS * self.timescale()
    }

    fn announce_line(&self, index: usize, skipped: bool) {
        if let Some(line) = self.lyrics_lines().get(index) {
            self.emit("LyricsLineEvent", json!({"lineIndex": index, "line": line, "skipped": skipped}));
        }
    }

    fn next_line(&self) -> usize {
        self.lyrics_index.map_or(0, |index| index + 1)
    }

    fn move_to_position(&mut self, position: f64, may_go_back: bool) {
        let times = (0..).map_while(|index| self.line_time(index));
        let found = times.take_while(|time| *time <= position).count().checked_sub(1);
        if found == self.lyrics_index || (!may_go_back && found < self.lyrics_index) {
            return;
        }
        let expected = self.next_line();
        self.lyrics_index = found;
        if let Some(index) = found {
            self.announce_line(index, index > expected);
        }
    }

    pub(super) fn find_lyrics_line(&mut self) {
        if self.lyrics.is_some() {
            self.move_to_position(self.lyrics_position(), true);
            self.sync_lyrics(true);
        }
    }

    pub(super) fn sync_lyrics(&mut self, force: bool) {
        if !self.lyrics_subscribed || self.lyrics.is_none() || (self.lyrics_timer.is_some() && !force) {
            return;
        }
        let position = self.lyrics_position();
        self.move_to_position(position, false);
        let next = self.next_line();
        if let Some(time) = self.line_time(next) {
            let delay = (time - position).max(0.0) / self.timescale();
            self.lyrics_timer = Some(self.after(delay, move |state| state.reach_line(next, time)));
        }
    }

    fn reach_line(&mut self, index: usize, time: f64) {
        self.lyrics_timer = None;
        if !self.lyrics_subscribed || self.line_time(index).is_none() {
            return;
        }
        let drift = self.lyrics_position() - time;
        if drift >= EARLY_MS {
            if drift.abs() > LARGE_DRIFT_MS {
                self.base_position -= drift * 0.25;
            }
            self.lyrics_index = Some(index);
            self.announce_line(index, drift > SKIPPED_AFTER_MS);
        }
        self.sync_lyrics(true);
    }

    pub fn subscribe_lyrics(&mut self, skip_track_source: bool) {
        log!("debug", "Player", "[Action: subscribeLyrics] Method invoked for guild {}", self.guild);
        if self.lyrics_subscribed {
            return;
        }
        self.lyrics_subscribed = true;
        self.skip_track_source = skip_track_source;
        if self.is_playing()
            && let Some(player) = self.me.upgrade()
        {
            tokio::spawn(async move { player.load_lyrics().await });
        }
    }

    pub fn unsubscribe_lyrics(&mut self) {
        log!("debug", "Player", "[Action: unsubscribeLyrics] Method invoked for guild {}", self.guild);
        self.lyrics_subscribed = false;
        self.skip_track_source = false;
        self.lyrics = None;
        self.lyrics_index = None;
        self.lyrics_timer = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_line_lengths_reach_to_the_next_line() {
        let found = json!({"provider": "lrclib", "lines": [
            {"text": "a", "time": 1000, "duration": 0},
            {"text": "b", "time": 2500, "duration": 700, "words": [{"text": "b"}]},
            {"text": "c", "time": 4000, "duration": 0}
        ]});
        let lyrics = payload("youtube", &found);
        assert_eq!(lyrics["text"], "a\nb\nc");
        assert_eq!(
            lyrics["lines"][0],
            json!({"timestamp": 1000, "duration": 1500, "line": "a", "words": [], "plugin": {}})
        );
        assert_eq!(lyrics["lines"][1]["duration"], 700);
        assert_eq!(lyrics["lines"][1]["words"], json!([{"text": "b"}]));
        assert_eq!(lyrics["lines"][2]["duration"], 0);
    }
}
