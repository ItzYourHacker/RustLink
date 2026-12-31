use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;

use super::actions::Turn;
use super::endings::Urgency;
use super::events::eternalbox;
use super::{Awaited, Failure, Player, State, Track};
use crate::audio::decode::Window;
use crate::audio::resource::{Resource, Settings};
use crate::js;
use crate::log;
use crate::plugins::sound::Sound;
use crate::sources::{Want, at_player, info_of};
use crate::streams::{self, AudioStream, Notice, StreamRequest};
use crate::track::TrackInfo;

const NO_URL_WAIT: Duration = Duration::from_millis(1600);
pub(super) const RANGED_SEEK: &str = "seekeable-seek";
const NOT_SEEKABLE: &str = "local";
const LONGEST_OPENING: Duration = Duration::from_secs(15);
const TOO_SLOW: &str = "TOO_SLOW";
const NOT_RANGED: &[&str] = &["sabr", "hls", "dash"];

#[derive(Clone, Copy, PartialEq)]
pub enum Sought {
    Done,
    Late,
    Failed,
}

enum Origin {
    Source { start: f64 },
    Range { start: f64 },
}

fn exception_message(data: &Value) -> Option<String> {
    let exception = js::at(data, "exception");
    js::truthy(exception).then(|| js::to_text(js::at(exception, "message")))
}

fn stream_track(data: &Value, track: &TrackInfo) -> TrackInfo {
    let mirrored = js::at(data, "newTrack.info");
    if mirrored.is_object() { info_of(mirrored) } else { track.clone() }
}

fn filled<'a>(data: &'a Value, name: &str) -> Option<&'a str> {
    js::at(data, name).as_str().filter(|text| !text.is_empty())
}

fn is_ranged(data: &Value, source: &str) -> bool {
    let protocol = filled(data, "protocol").unwrap_or_default();
    source != NOT_SEEKABLE && filled(data, "url").is_some() && !NOT_RANGED.contains(&protocol)
}

impl State {
    fn settings(&mut self, kind: String, window: Window) -> Settings {
        let mixer = self.shared_mixer();
        let audio = |name: &str| self.setting("playback.audio").get(name).and_then(Value::as_f64);
        Settings {
            kind,
            filters: self.filters.clone(),
            volume: self.volume / 100.0,
            normalize: self.normalize,
            lookahead: audio("lookaheadMs"),
            gate: audio("gateThresholdLUFS"),
            quality: self.quality(),
            silence: self.setting("playback.audio.automix.silenceThresholdDb").as_f64(),
            mixer,
            window,
            crossfade: self.crossfades(),
            player: self.me.clone(),
            sound: Sound::open(&self.app),
        }
    }

    fn keep_stream(&mut self, data: &Value) {
        self.stream = data.clone();
        if self.stream.is_object() {
            self.stream["trackInfo"] = js::at(&self.track_json(), "info").clone();
        }
    }

    fn take_over(&mut self, resource: &Resource, position: f64, context: &str, seeking: bool) {
        self.cleanup(context);
        if seeking {
            self.prepare_seek_fade(resource);
        } else {
            self.arm_start_fade(resource);
        }
        if context != RANGED_SEEK {
            let filters = self.filters.clone();
            self.set_filters(&filters);
        }
        self.resource = Some(resource.clone());
        self.mark_consumed(position, 0.0);
        self.rebase(position);
        let waits = seeking && self.paused;
        if waits {
            self.paused_at = Some(position);
        }
        match &mut self.connection {
            Some(connection) if waits => connection.hold(resource.clone()),
            Some(connection) => connection.play(resource.clone()),
            None => {}
        }
    }
}

impl Player {
    pub(super) async fn find_stream(&self, track: &TrackInfo, refresh: bool) -> Result<Value, Failure> {
        let want = Want { refresh, unchecked: !refresh, ..Want::default() };
        Ok(at_player(self.app.sources.track_url(&self.app, track, want, false)).await?)
    }

    pub(super) async fn load(
        &self,
        track: &TrackInfo,
        data: &Value,
        start: Option<f64>,
    ) -> Result<AudioStream, Failure> {
        let info = stream_track(data, track);
        let url = filled(data, "url").unwrap_or_default();
        log!("debug", "Player", "Fetching stream resource from source for guild {}", self.guild);
        let request = StreamRequest {
            track: &info,
            url,
            protocol: filled(data, "protocol").unwrap_or_default(),
            data: js::at(data, "additionalData"),
            start: start.unwrap_or_default(),
        };
        let stream = at_player(self.app.sources.load_stream(&self.app, request)).await?;
        log!("debug", "Player", "Successfully fetched stream resource for guild {}", self.guild);
        Ok(stream)
    }

    pub(super) async fn stream(
        &self,
        track: &TrackInfo,
        data: &Value,
        start: Option<f64>,
    ) -> Result<(AudioStream, String), Failure> {
        let mut stream = self.load(track, data, start).await?;
        let kind = stream.kind.take().filter(|kind| !kind.is_empty());
        let kind = kind.or_else(|| filled(data, "format").map(str::to_owned)).unwrap_or_default();
        self.pass_on(stream.notices.take());
        Ok((stream, kind))
    }

    fn pass_on(&self, notices: Option<UnboundedReceiver<Notice>>) {
        let Some(mut notices) = notices else { return };
        let player = self.run(|state| state.me.clone());
        tokio::spawn(async move {
            while let Some((name, key, notice)) = notices.recv().await {
                let Some(player) = player.upgrade() else { break };
                player.run(|state| {
                    let track = state.shown.clone().unwrap_or_else(|| state.track_json());
                    state.emit(name, json!({"track": track, key: notice}));
                });
            }
        });
    }

    async fn resource(
        &self,
        track: &TrackInfo,
        data: &Value,
        origin: Origin,
        end: Option<f64>,
    ) -> Result<Resource, Failure> {
        let (feed, kind, window) = match origin {
            Origin::Source { start } => {
                let (stream, kind) = self.stream(track, data, Some(start)).await?;
                let dropped = if track.is_stream { 0.0 } else { start / 1000.0 };
                (stream.feed, kind, Window { dropped, ..Window::default() })
            }
            Origin::Range { start } => {
                let source = stream_track(data, track).source_name;
                let feed = at_player(self.app.sources.ranged(&self.app, &source, data)).await?;
                let end = end.filter(|end| *end > 0.0).map(|end| end / 1000.0);
                let guessed = || filled(data, "url").map(streams::extension).unwrap_or_default();
                let kind = filled(data, "format").map_or_else(guessed, str::to_owned);
                (feed, kind, Window { start: start / 1000.0, end, dropped: 0.0 })
            }
        };
        let settings = self.run(|state| state.settings(kind, window));
        let resource = Resource::new(feed, settings)?;
        if window.start > 0.0 || window.dropped > 0.0 {
            let ready = async {
                resource.opened().await?;
                resource.readable().await;
                Ok::<_, String>(())
            };
            timeout(LONGEST_OPENING, ready).await.map_err(|_| Failure {
                message: String::from("The song took too long to open"),
                cause: Some(TOO_SLOW),
            })??;
        }
        Ok(resource)
    }

    fn is_current(&self, turn: Turn) -> bool {
        self.run(|state| state.is_current(turn))
    }

    pub(super) fn fail(&self, turn: Turn, failure: &Failure) {
        self.run(|state| {
            if state.is_current(turn) {
                state.on_error(failure);
            }
        });
    }

    async fn ready_for_playback(&self, turn: Turn) -> bool {
        let guild = &self.guild;
        let waiting = self.run(|state| {
            state.open_connection();
            if state.connection.as_ref().is_some_and(|connection| connection.is_ready()) {
                return None;
            }
            log!("debug", "Player", "Waiting for voice connection to be ready for guild {guild}");
            state.wait_for(Awaited::Connected)
        });
        if let Some(connected) = waiting
            && let Err(failure) = self.outlast(false, connected).await
        {
            log!(
                "warn",
                "Player",
                "Timeout or error while waiting for voice connection on guild {guild}: Error: {}",
                failure.message
            );
        }
        let ready = self.run(|state| state.connection.as_ref().is_some_and(|connection| connection.is_ready()));
        if !ready {
            let failure = Failure {
                message: format!("Voice connection timed out for guild {guild} (missing UDP info)."),
                cause: Some("VOICE_CONNECTION_TIMEOUT"),
            };
            self.fail(turn, &failure);
        }
        ready
    }

    async fn connect_and_play(&self, data: &Value, position: f64, context: &str, turn: Turn) -> Result<bool, Failure> {
        let guild = &self.guild;
        let Some(track) = self.run(|state| state.track.clone().filter(|_| state.is_current(turn))) else {
            return Ok(false);
        };
        if !self.ready_for_playback(turn).await {
            return Ok(false);
        }
        let source = stream_track(data, &track.info).source_name;
        let ranged = position > 0.0 && is_ranged(data, &source);
        let mut resource = None;
        if ranged {
            let shown = js::number_to_string(position);
            log!("debug", "Player", "Seeking with Seekeable to {shown}ms for guild {guild}");
            match self.resource(&track.info, data, Origin::Range { start: position }, track.end()).await {
                Ok(found) => resource = Some(found),
                Err(failure) => log!(
                    "error",
                    "Player",
                    "Seekeable resource creation failed for guild {guild}: {}. Falling back to old method.",
                    failure.message
                ),
            }
        }
        let resource = match resource {
            Some(resource) => resource,
            None => match self.resource(&track.info, data, Origin::Source { start: position }, None).await {
                Ok(resource) => resource,
                Err(failure) => {
                    self.fail(turn, &failure);
                    return Ok(false);
                }
            },
        };
        self.start_resource(resource, position, context, turn).await
    }

    async fn start_resource(
        &self,
        resource: Resource,
        position: f64,
        context: &str,
        turn: Turn,
    ) -> Result<bool, Failure> {
        let started = self.run(|state| {
            if state.destroying || state.track.is_none() || !state.is_current(turn) {
                return None;
            }
            let seeking = turn.seek.is_some();
            let action = if seeking { " after source seek" } else { "" };
            log!("debug", "Player", "Playing resource for guild {}{action}", state.guild);
            let waits = seeking && state.paused;
            let waiter = if waits { None } else { Some(state.wait_for(Awaited::Playing)?) };
            state.take_over(&resource, position, context, seeking);
            Some(waiter)
        });
        let Some(started) = started else {
            resource.destroy();
            return Ok(false);
        };
        if let Some(started) = started {
            self.outlast(true, started).await?;
        }
        self.run(|state| {
            let is_current = state.is_current(turn);
            if is_current {
                state.rebase(position);
            }
            Ok(is_current)
        })
    }

    pub(super) async fn start_playback(&self, start: f64, turn: Turn) -> Result<bool, Failure> {
        let guild = &self.guild;
        let started = self
            .run(|state| state.track.clone().filter(|_| state.is_current(turn)).map(|track| (track, state.recovering)));
        let Some((track, refresh)) = started else {
            return Ok(false);
        };
        let data = self.find_stream(&track.info, refresh).await?;
        let same = self.run(|state| {
            let is_current = state.is_current(turn);
            let Some(current) = state.track.as_mut().filter(|_| is_current) else { return false };
            let mirrored = js::at(&data, "newTrack.info");
            if mirrored.is_object() && js::at(mirrored, "identifier") != track.info.identifier.as_str() {
                let mut plugin = js::at(&current.json, "pluginInfo").clone();
                if !plugin.is_object() {
                    plugin = json!({});
                }
                plugin["mirroredTrack"] = mirrored.clone();
                current.json["pluginInfo"] = plugin;
            }
            state.keep_stream(&data);
            true
        });
        if !same {
            return Ok(false);
        }
        log!("debug", "Player", "Got track URL for guild {guild}");
        if let Some(message) = exception_message(&data) {
            self.fail(turn, &Failure::from(message));
            return Ok(false);
        }
        if !self.connect_and_play(&data, start, "start-playback", turn).await? {
            return Ok(false);
        }
        self.run(|state| {
            if !state.is_current(turn) {
                return;
            }
            state.schedule_end(start);
            state.stuck_ms = 0.0;
            state.analyze_ending(Urgency::Later);
            state.load_sponsor_segments();
        });
        Ok(true)
    }

    pub async fn seek(self: &Arc<Self>, position: Option<f64>, end: Option<Option<f64>>, recovers: bool) -> Sought {
        let guild = &self.guild;
        let accepted = self.run(|state| {
            let shown = position.map_or_else(|| String::from("undefined"), js::number_to_string);
            log!("debug", "Player", "[Action: seek] Method invoked for guild {guild} with target position: {shown}ms");
            state.accept_seek(position)
        });
        let Some((target, turn)) = accepted else { return Sought::Failed };
        let result = self.perform_seek(target, end, recovers, turn).await;
        self.run(|state| {
            if !state.is_current(turn) && state.track.is_some() {
                return Sought::Failed;
            }
            let sought = match result {
                Ok(from) => {
                    if let Some(from) = from {
                        state.after_seek(target, from);
                    }
                    if from.is_some() { Sought::Done } else { Sought::Failed }
                }
                Err(failure) => {
                    let is_late = failure.cause == Some(TOO_SLOW);
                    let goes_on = !recovers && (is_late || failure.cause.is_none()) && state.audio().is_some();
                    let shown = js::number_to_string(target);
                    let reason = &failure.message;
                    if recovers && is_late {
                        log!("warn", "Player", "Could not resume at {shown}ms for guild {guild} yet: {reason}");
                        Sought::Late
                    } else if goes_on {
                        log!("warn", "Player", "Could not seek to {shown}ms for guild {guild}, playing on: {reason}");
                        Sought::Failed
                    } else {
                        log!("error", "Player", "Seek failed for guild {guild} Error: {reason}");
                        state.on_error(&failure);
                        Sought::Failed
                    }
                }
            };
            state.seeking = false;
            sought
        })
    }

    async fn perform_seek(
        &self,
        target: f64,
        end: Option<Option<f64>>,
        recovers: bool,
        turn: Turn,
    ) -> Result<Option<f64>, Failure> {
        let has_url = || self.run(|state| filled(&state.stream, "url").is_some());
        if !has_url() {
            log!("debug", "Player", "No stream info URL available for seek. awaiting getTrackUrl.");
            tokio::time::sleep(NO_URL_WAIT).await;
            if has_url() {
                log!("debug", "Player", "Stream info URL became available during wait.");
            } else {
                log!("debug", "Player", "Still no stream info URL available for seek.");
                if let Some(track) = self.run(|state| state.track.clone()) {
                    let data = self.find_stream(&track.info, false).await?;
                    if !self.keep_current(&data, turn) {
                        return Ok(None);
                    }
                    log!("debug", "Player", "Fetched stream info URL for seek after wait.");
                }
            }
        }
        let current = self.run(|state| {
            let track = state.track.as_mut().filter(|_| turn.seek == Some(state.seek_turn))?;
            if let Some(end) = end {
                track.set_end(end);
            }
            Some((track.clone(), state.stream.clone(), state.position()))
        });
        let Some((track, stream, from)) = current.filter(|_| self.is_current(turn)) else { return Ok(None) };
        let source = stream_track(&stream, &track.info).source_name;
        let ranged = is_ranged(&stream, &source);
        if ranged {
            match self.ranged_seek(target, &track, stream, recovers, turn).await {
                Ok(done) => return Ok(done.then_some(from)),
                Err(_) if !self.is_current(turn) => return Ok(None),
                Err(failure) if failure.cause.is_some() => return Err(failure),
                Err(failure) => log!(
                    "warn",
                    "Player",
                    "Seeking with a byte range failed for guild {}: {}. Reading the song from its start.",
                    self.guild,
                    failure.message
                ),
            }
        }
        let done = self.source_seek(target, &track, recovers || ranged, turn).await?;
        Ok(done.then_some(from))
    }

    fn keep_current(&self, data: &Value, turn: Turn) -> bool {
        self.run(|state| {
            let is_current = state.is_current(turn);
            if is_current {
                state.keep_stream(data);
            }
            is_current
        })
    }

    async fn ranged_seek(
        &self,
        position: f64,
        track: &Track,
        mut stream: Value,
        recovers: bool,
        turn: Turn,
    ) -> Result<bool, Failure> {
        let guild = &self.guild;
        let shown = js::number_to_string(position);
        log!("debug", "Player", "Seeking with Seekeable to {shown}ms for guild {guild}");
        let info = stream_track(&stream, &track.info);
        if recovers || matches!(info.source_name.as_str(), "youtube" | "ytmusic") {
            match self.find_stream(&info, true).await {
                Ok(mut fresh) => {
                    if let (Some(copy), Some(fresh)) = (stream.get("newTrack"), fresh.as_object_mut()) {
                        fresh.entry("newTrack").or_insert_with(|| copy.clone());
                    }
                    if let Some(message) = exception_message(&fresh) {
                        log!("debug", "Player", "URL refresh for seek returned exception: {message}");
                    } else if filled(&fresh, "url").is_some() && self.keep_current(&fresh, turn) {
                        log!("debug", "Player", "Refreshed URL for seek to {shown}ms for guild {guild}");
                        stream = fresh;
                    }
                }
                Err(failure) => {
                    log!("debug", "Player", "URL refresh for seek threw: {}", failure.message);
                }
            }
        }
        let resource = self.resource(&track.info, &stream, Origin::Range { start: position }, track.end()).await?;
        self.start_resource(resource, position, RANGED_SEEK, turn).await
    }

    async fn source_seek(&self, position: f64, track: &Track, refresh: bool, turn: Turn) -> Result<bool, Failure> {
        let guild = &self.guild;
        let shown = js::number_to_string(position);
        log!("debug", "Player", "Seeking using source (native) to {shown}ms for guild {guild}");
        let data = self.find_stream(&track.info, refresh).await?;
        if !self.keep_current(&data, turn) {
            return Ok(false);
        }
        if let Some(message) = exception_message(&data) {
            return Err(Failure::from(message));
        }
        if !self.ready_for_playback(turn).await {
            return Ok(false);
        }
        let resource = self.resource(&track.info, &data, Origin::Source { start: position }, None).await?;
        self.start_resource(resource, position, "source-seek", turn).await
    }

    pub async fn preload(&self, track: Track) -> bool {
        let guild = &self.guild;
        let identifier = &track.info.identifier;
        log!("debug", "Player", "[Action: preload] Method invoked for guild {guild} with track {identifier}");
        let duplicate = self.run(|state| {
            if state.destroying {
                log!("debug", "Player", "[Action: preload] Aborted for guild {guild}: player is destroying");
                return Some(false);
            }
            let queued = state.next_resource.is_some() || state.is_crossfade_queued();
            if queued && state.next.as_ref().is_some_and(|next| next.same(&track)) {
                log!("debug", "Player", "Skipping duplicate preload for {guild}");
                state.reschedule_crossfade(None);
                return Some(true);
            }
            state.drop_next();
            state.queue_crossfade(&track).then_some(true)
        });
        if let Some(result) = duplicate {
            return result;
        }
        let turn = self.run(|state| state.queue_turn);
        let attempt = async {
            let data = self.find_stream(&track.info, false).await?;
            if exception_message(&data).is_some() {
                return Ok(None);
            }
            let origin = Origin::Source { start: 0.0 };
            let resource = self.resource(&track.info, &data, origin, None).await.ok();
            Ok::<_, Failure>(resource.map(|resource| (data, resource)))
        };
        match attempt.await {
            Ok(Some((mut data, resource))) => {
                data["trackInfo"] = js::at(&track.json, "info").clone();
                self.run(|state| {
                    let wanted = state.queue_turn == turn;
                    if wanted {
                        state.next = Some(track);
                        state.next_resource = Some(resource);
                        state.next_stream = data;
                    }
                    wanted
                })
            }
            Ok(None) => false,
            Err(failure) => {
                log!("error", "Player", "Preload failed for guild {guild}: {}", failure.message);
                false
            }
        }
    }

    async fn holo_track(&self, track: &Track) -> Option<Value> {
        let wanted = js::truthy(self.app.setting("experimental.enableHoloTracks"))
            && matches!(track.info.source_name.as_str(), "youtube" | "ytmusic");
        let youtube = self.app.sources.youtube(&self.app).await.filter(|_| wanted)?;
        youtube.holo_track(&self.app, &track.json).await
    }

    pub(super) async fn announce_start(&self) {
        let Some((track, quality, turn)) = self.run(|state| {
            let itag = js::at(&state.stream, "format.itag");
            state.track.as_ref().map(|track| (track.clone(), itag.clone(), state.turn))
        }) else {
            return;
        };
        let shown = self.holo_track(&track).await.unwrap_or(track.json);
        self.run(|state| {
            if state.turn != turn {
                return;
            }
            state.shown = Some(shown.clone());
            state.emit("TrackStartEvent", json!({"track": shown, "playingQuality": quality}));
            state.app.plugins.hook("playing", "onTrackStart", || json!([state.guild, shown]));
            if js::at(&shown, "info.sourceName") == "eternalbox" {
                state.emit("EternalBoxInfoEvent", json!({"track": shown, "eternalbox": eternalbox(&shown)}));
            }
        });
        if self.run(|state| state.lyrics_subscribed) {
            self.load_lyrics().await;
        }
    }
}
