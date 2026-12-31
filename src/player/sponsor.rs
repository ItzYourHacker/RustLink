use std::sync::Arc;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::playback::Sought;
use super::{Player, State, Track};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::Call;
use crate::track::number;

const CATEGORIES: [&str; 8] =
    ["sponsor", "selfpromo", "interaction", "intro", "outro", "preview", "music_offtopic", "filler"];
const DEFAULT_API: &str = "https://sponsor.ajay.app";
const DEFAULT_MARGIN_MS: f64 = 150.0;

pub struct Sponsor {
    pub enabled: Value,
    pub categories: Value,
    pub action_types: Value,
    pub segments: Vec<Value>,
    pub last_skipped: Value,
    pub skip_margin: Value,
}

impl Sponsor {
    pub fn new(config: &Value) -> Self {
        let or = |name: &str, otherwise: Value| {
            Some(js::at(config, name)).filter(|value| !value.is_null()).cloned().unwrap_or(otherwise)
        };
        Self {
            enabled: or("enabled", false.into()),
            categories: or("categories", CATEGORIES.as_slice().into()),
            action_types: or("actionTypes", json!(["skip"])),
            segments: Vec::new(),
            last_skipped: Value::Null,
            skip_margin: or("skipMarginMs", number(DEFAULT_MARGIN_MS)),
        }
    }

    pub fn json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "categories": self.categories,
            "actionTypes": self.action_types,
            "segments": self.segments,
            "lastSkippedUuid": self.last_skipped,
            "skipMarginMs": self.skip_margin
        })
    }

    pub fn is_enabled(&self) -> bool {
        js::truthy(&self.enabled)
    }

    fn segment_at(&self, position: f64) -> Option<&Value> {
        let lists = |list: &Value, item: &Value| list.as_array().is_some_and(|list| list.contains(item));
        let margin = self.skip_margin.as_f64().unwrap_or(f64::NAN);
        self.segments.iter().find(|segment| {
            let time = |name: &str| js::at(segment, name).as_f64().unwrap_or(f64::NAN);
            lists(&self.categories, js::at(segment, "category"))
                && lists(&self.action_types, js::at(segment, "actionType"))
                && position + margin >= time("start")
                && position < time("end")
                && &self.last_skipped != js::at(segment, "uuid")
        })
    }
}

fn texts(list: &Value) -> impl Iterator<Item = String> {
    list.as_array().into_iter().flatten().map(js::to_text)
}

fn milliseconds(value: &Value) -> Value {
    number(js::round(value.as_f64().unwrap_or(f64::NAN) * 1000.0))
}

fn shown_segment(segment: &Value) -> Value {
    let field = |name: &str| js::at(segment, name);
    json!({
        "uuid": field("UUID"),
        "start": milliseconds(field("segment.0")),
        "end": milliseconds(field("segment.1")),
        "category": field("category"),
        "actionType": field("actionType"),
        "votes": field("votes"),
        "locked": field("locked"),
        "videoDuration": milliseconds(field("videoDuration")),
        "description": field("description").as_str().unwrap_or_default()
    })
}

async fn fetch(app: &App, video: &str, categories: &Value, action_types: &Value) -> Result<Vec<Value>, String> {
    let digest = Sha256::digest(video.as_bytes());
    let prefix = format!("{:02x}{:02x}", digest[0], digest[1]);
    let wanted = texts(categories).map(|category| ("category", category));
    let wanted = wanted.chain(texts(action_types).map(|action| ("actionType", action)));
    let query = url::form_urlencoded::Serializer::new(String::new()).extend_pairs(wanted).finish();
    let api = app.setting("playback.sponsorblock.api").as_str().unwrap_or(DEFAULT_API).trim_end_matches('/');
    let url = format!("{api}/api/skipSegments/{prefix}?{query}");
    log!("debug", "SponsorBlock", "Fetching segments for video {video} (prefix: {prefix}) from {url}");
    let started = js::now_ms();
    let reply = app.net.request(&Call::get(&url)).await?;
    let (status, took) = (reply.status, js::now_ms() - started);
    if status != 200 {
        log!("warn", "SponsorBlock", "API returned status {status} for video {video} after {took}ms");
        return Ok(Vec::new());
    }
    let Some(entries) = reply.body.as_array() else {
        log!("debug", "SponsorBlock", "No segments found for prefix {prefix} (Status: {status}, Duration: {took}ms)");
        return Ok(Vec::new());
    };
    let found = entries.iter().find(|entry| js::at(entry, "videoID") == video);
    let Some(segments) = found.and_then(|entry| js::at(entry, "segments").as_array()) else {
        log!(
            "debug",
            "SponsorBlock",
            "No exact match for video {video} in prefix results (Results: {}, Duration: {took}ms)",
            entries.len()
        );
        return Ok(Vec::new());
    };
    log!("debug", "SponsorBlock", "Successfully loaded {} segments for video {video} in {took}ms", segments.len());
    Ok(segments.iter().map(shown_segment).collect())
}

impl State {
    pub(super) fn load_sponsor_segments(&mut self) {
        self.sponsor.segments.clear();
        self.sponsor.last_skipped = Value::Null;
        let from_youtube = |track: &&Track| matches!(track.info.source_name.as_str(), "youtube" | "ytmusic");
        let Some(track) = self.track.as_ref().filter(from_youtube) else { return };
        let video = track.info.identifier.clone();
        let guild = self.guild.clone();
        if !self.sponsor.is_enabled() {
            log!("debug", "Player", "[SponsorBlock][{guild}] Auto-skip disabled, skipping segment fetch for {video}");
            return;
        }
        log!("debug", "Player", "[SponsorBlock][{guild}] Initiating segment fetch for video {video}");
        let (categories, action_types) = (self.sponsor.categories.clone(), self.sponsor.action_types.clone());
        let (app, player) = (Arc::clone(&self.app), self.me.clone());
        tokio::spawn(async move {
            let segments = fetch(&app, &video, &categories, &action_types).await.unwrap_or_else(|reason| {
                log!("warn", "SponsorBlock", "Failed to fetch segments for video {video}: Error: {reason}");
                Vec::new()
            });
            if let Some(player) = player.upgrade() {
                player.run(|state| state.apply_segments(&video, segments));
            }
        });
    }

    fn apply_segments(&mut self, video: &str, segments: Vec<Value>) {
        let guild = self.guild.clone();
        if self.destroying || self.track.as_ref().is_none_or(|track| track.info.identifier != video) {
            log!(
                "debug",
                "Player",
                "[SponsorBlock][{guild}] Ignoring fetched segments for {video} (track changed or player destroyed)"
            );
            return;
        }
        log!("info", "Player", "[SponsorBlock][{guild}] Applied {} segments for video {video}", segments.len());
        self.sponsor.segments = segments;
        if !self.sponsor.segments.is_empty() {
            self.emit("SponsorBlockSegmentsLoadedEvent", json!({"segments": self.sponsor.segments}));
            self.send_update();
        }
    }

    pub fn sponsor(&self) -> Value {
        log!("debug", "Player", "[Action: getSponsorBlock] Method invoked for guild {}", self.guild);
        self.sponsor.json()
    }

    pub fn update_sponsor(&mut self, updates: &Value) {
        log!("debug", "Player", "[Action: updateSponsorBlock] Method invoked for guild {}", self.guild);
        let sponsor = &mut self.sponsor;
        for (name, field) in [
            ("enabled", &mut sponsor.enabled),
            ("categories", &mut sponsor.categories),
            ("actionTypes", &mut sponsor.action_types),
            ("skipMarginMs", &mut sponsor.skip_margin),
        ] {
            if let Some(value) = updates.get(name) {
                *field = value.clone();
            }
        }
    }

    pub fn set_segments(&mut self, segments: Vec<Value>) {
        log!("debug", "Player", "[Action: setSponsorBlockSegments] Method invoked for guild {}", self.guild);
        self.sponsor.segments = segments;
        self.sponsor.last_skipped = Value::Null;
    }

    pub fn clear_sponsor(&mut self) {
        log!("debug", "Player", "[Action: clearSponsorBlock] Method invoked for guild {}", self.guild);
        self.sponsor.segments.clear();
        self.sponsor.last_skipped = Value::Null;
    }

    fn announce_skip(&self, segment: &Value) {
        self.emit("SponsorBlockSegmentSkippedEvent", json!({"track": self.track_json(), "segment": segment}));
    }

    pub(super) fn skip_segment(&mut self, position: f64) -> bool {
        let Some(segment) = self.sponsor.segment_at(position).filter(|_| self.sponsor.is_enabled()).cloned() else {
            return false;
        };
        let Some((player, track)) = self.me.upgrade().zip(self.track.as_ref()) else { return false };
        let text = |name: &str| js::to_text(js::at(&segment, name));
        let end = js::at(&segment, "end").as_f64().unwrap_or_default();
        log!(
            "info",
            "Player",
            "[SponsorBlock][{}] Skipping segment: uuid={} category={} start={}ms end={}ms (Skipped: {}ms) for video {}",
            self.guild,
            text("uuid"),
            text("category"),
            text("start"),
            text("end"),
            js::number_to_string(end - position),
            track.info.identifier
        );
        self.sponsor.last_skipped = js::at(&segment, "uuid").clone();
        if track.length() > 0.0 && end >= track.length() {
            self.announce_skip(&segment);
            self.end_stream("finished");
        } else {
            tokio::spawn(async move { player.jump_over(segment, end).await });
        }
        true
    }
}

impl Player {
    async fn jump_over(self: Arc<Self>, segment: Value, end: f64) {
        let jumped = self.seek(Some(end), None, false).await == Sought::Done;
        let (guild, shown) = (&self.guild, js::number_to_string(end));
        self.run(|state| {
            if jumped {
                log!("debug", "Player", "[SponsorBlock][{guild}] Successfully jumped to {shown}ms");
                state.announce_skip(&segment);
            } else {
                let uuid = js::to_text(js::at(&segment, "uuid"));
                log!("warn", "Player", "[SponsorBlock][{guild}] Failed to jump to {shown}ms for segment {uuid}");
                state.sponsor.last_skipped = Value::Null;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments_are_read_as_the_service_sends_them() {
        let sent = json!({
            "category": "sponsor", "actionType": "skip", "segment": [2.5, 61.0301], "UUID": "abc",
            "videoDuration": 213.061, "locked": 0, "votes": 4, "description": ""
        });
        let shown = json!({
            "uuid": "abc", "start": 2500, "end": 61030, "category": "sponsor", "actionType": "skip",
            "votes": 4, "locked": 0, "videoDuration": 213061, "description": ""
        });
        assert_eq!(shown_segment(&sent), shown);
    }

    #[test]
    fn a_segment_is_skipped_once_and_only_for_wanted_categories() {
        let mut sponsor = Sponsor::new(&json!({"enabled": true, "categories": ["sponsor"]}));
        let segment = json!({"uuid": "a", "start": 1000, "end": 5000, "category": "sponsor", "actionType": "skip"});
        let other = json!({"uuid": "b", "start": 0, "end": 9000, "category": "intro", "actionType": "skip"});
        sponsor.segments = vec![other, segment.clone()];
        assert_eq!(sponsor.segment_at(800.0), None);
        assert_eq!(sponsor.segment_at(860.0), Some(&segment));
        assert_eq!(sponsor.segment_at(5000.0), None);
        sponsor.last_skipped = "a".into();
        assert_eq!(sponsor.segment_at(2000.0), None);
    }
}
