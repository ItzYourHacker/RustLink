mod actions;
mod command;
mod crossfading;
pub mod endings;
mod events;
mod fading;
mod filters;
mod lyrics;
mod mixes;
mod playback;
mod sponsor;
mod update;

use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::oneshot;
use tokio::task::{AbortHandle, JoinHandle};

use crate::app::App;
use crate::audio::decode::Quality;
use crate::audio::ducking::{self, Ducking};
use crate::audio::resource::{Resource, SharedMixer};
use crate::js;
use crate::log;
use crate::sessions::Outlet;
use crate::track::{TrackInfo, number};
use crate::voice::connection::{Connection, Status};
use crate::voice::relay::Relay;

use crossfading::Crossfading;
use events::Repairs;

pub use actions::{Play, VoiceUpdate};
pub use command::voice_update;
pub use sponsor::Sponsor;

const FRAME_MS: f64 = 20.0;
const LEAST_STUCK_MS: u64 = 30_000;
const STUCK_MARGIN_MS: u64 = 5000;

pub struct Timer(Option<AbortHandle>);

impl Timer {
    pub fn of<T>(task: &JoinHandle<T>) -> Self {
        Self(Some(task.abort_handle()))
    }

    pub fn detach(mut self) {
        self.0 = None;
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        if let Some(task) = &self.0 {
            task.abort();
        }
    }
}

pub fn after(player: &Weak<Player>, delay: Duration, act: impl FnOnce(&mut State) + Send + 'static) -> Timer {
    let player = player.clone();
    Timer::of(&tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        if let Some(player) = player.upgrade() {
            player.run(act);
        }
    }))
}

pub fn every(player: &Weak<Player>, period: Duration, act: impl Fn(&mut State) + Send + 'static) -> Timer {
    let player = player.clone();
    Timer::of(&tokio::spawn(async move {
        let mut timer = tokio::time::interval(period);
        timer.tick().await;
        loop {
            timer.tick().await;
            let Some(player) = player.upgrade() else { break };
            player.run(&act);
        }
    }))
}

pub fn within<R>(state: &mut State, act: impl FnOnce(&mut Connection) -> R) -> Option<R> {
    state.connection.as_mut().map(act)
}

pub struct Failure {
    pub message: String,
    pub cause: Option<&'static str>,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self { message, cause: None }
    }
}

#[derive(Clone)]
pub struct Track {
    pub json: Value,
    pub info: TrackInfo,
}

impl Track {
    pub fn new(json: Value) -> Self {
        let audio_track = js::at(&json, "audioTrackId").as_str().map(str::to_owned);
        let info = TrackInfo { audio_track, ..crate::sources::info_of(js::at(&json, "info")) };
        Self { json, info }
    }

    fn end(&self) -> Option<f64> {
        js::at(&self.json, "endTime").as_f64()
    }

    fn length(&self) -> f64 {
        self.end().filter(|end| *end > 0.0).unwrap_or(self.info.length)
    }

    fn set_end(&mut self, end: Option<f64>) {
        if let Some(json) = self.json.as_object_mut() {
            match end {
                Some(end) => json.insert(String::from("endTime"), number(end)),
                None => json.shift_remove("endTime"),
            };
        }
    }

    fn same(&self, other: &Self) -> bool {
        let encoded = js::at(&self.json, "encoded");
        (!self.info.identifier.is_empty() && self.info.identifier == other.info.identifier)
            || (js::truthy(encoded) && encoded == js::at(&other.json, "encoded"))
    }
}

#[derive(Clone, Default)]
pub struct Voice {
    pub session: Option<String>,
    pub token: Option<String>,
    pub endpoint: Option<String>,
    pub channel: Option<String>,
}

impl Voice {
    fn json(&self) -> Value {
        json!({"sessionId": self.session, "token": self.token, "endpoint": self.endpoint, "channelId": self.channel})
    }

    fn complete(&self) -> Option<(String, String, String)> {
        let filled = |text: &Option<String>| text.clone().filter(|text| !text.is_empty());
        Some((filled(&self.session)?, filled(&self.token)?, filled(&self.endpoint)?))
    }
}

#[derive(PartialEq)]
enum Awaited {
    Connected,
    Playing,
}

pub struct State {
    me: Weak<Player>,
    app: Arc<App>,
    pub guild: String,
    session_id: String,
    user: String,
    outlet: Arc<Outlet>,

    pub track: Option<Track>,
    shown: Option<Value>,
    next: Option<Track>,
    next_resource: Option<Resource>,
    next_stream: Value,
    resource: Option<Resource>,
    stream: Value,

    pub paused: bool,
    volume: f64,
    filters: Value,
    fading: Value,
    crossfade: Value,
    crossfading: Crossfading,
    normalize: bool,

    status: Status,
    pub connection: Option<Connection>,
    voice: Voice,
    last_manual_reconnect: i64,
    repairs: Repairs,
    waiters: Vec<(Awaited, oneshot::Sender<()>)>,

    sponsor: Sponsor,
    mixer: Option<SharedMixer>,
    mixes: Vec<mixes::Mix>,
    ducking: Option<Ducking>,
    ducking_timer: Option<Timer>,
    ducking_decoders: std::collections::HashMap<u32, opus::Decoder>,
    relay: Option<Relay>,

    end_timer: Option<Timer>,
    pause_timer: Option<Timer>,
    stop_timer: Option<Timer>,
    resuming: bool,
    start_fade_pending: bool,

    base_position: f64,
    base_packets: u64,
    lyrics_subscribed: bool,
    lyrics: Option<Value>,
    lyrics_index: Option<usize>,
    lyrics_timer: Option<Timer>,
    skip_track_source: bool,

    last_position: f64,
    stuck_ms: f64,
    pub last_data_at: i64,
    recovering: bool,
    recoveries: u32,
    recovery_position: f64,
    destroying: bool,
    turn: u64,
    queue_turn: u64,
    seek_turn: u64,
    updating: bool,
    seeking: bool,
    stopping: bool,
    paused_at: Option<f64>,
}

pub struct Player {
    pub guild: String,
    app: Arc<App>,
    state: Mutex<State>,
}

fn ducking_config(app: &App, fading: &Value) -> ducking::Config {
    let own = js::at(fading, "ducking");
    let source = if own.is_null() { app.setting("playback.audio.fading.ducking") } else { own };
    ducking::Config {
        enabled: js::at(source, "enabled").as_bool().unwrap_or(false),
        duration: js::at(source, "duration").as_f64().unwrap_or(500.0),
        target_volume: js::at(source, "targetVolume").as_f64().unwrap_or(0.15),
        curve: js::at(source, "curve").as_str().unwrap_or("linear").to_owned(),
    }
}

impl Player {
    pub fn new(app: &Arc<App>, outlet: Arc<Outlet>, session_id: &str, user: &str, guild: &str) -> Arc<Self> {
        let audio = |name: &str| app.setting("playback.audio").get(name).cloned().unwrap_or_default();
        let fading = audio("fading");
        let ducking = ducking_config(app, &fading);
        let player = Arc::new_cyclic(|me| Self {
            guild: guild.to_owned(),
            app: Arc::clone(app),
            state: Mutex::new(State {
                me: me.clone(),
                guild: guild.to_owned(),
                session_id: session_id.to_owned(),
                user: user.to_owned(),
                outlet,
                track: None,
                shown: None,
                next: None,
                next_resource: None,
                next_stream: Value::Null,
                resource: None,
                stream: Value::Null,
                paused: false,
                volume: app.setting("defaultVolume").as_f64().unwrap_or(100.0),
                filters: json!({}),
                crossfade: audio("crossfade"),
                crossfading: Crossfading::default(),
                normalize: js::truthy(&audio("loudnessNormalizer")),
                status: Status::Disconnected,
                connection: None,
                voice: Voice::default(),
                last_manual_reconnect: 0,
                repairs: Repairs::default(),
                waiters: Vec::new(),
                sponsor: Sponsor::new(app.setting("playback.sponsorblock")),
                mixer: None,
                mixes: Vec::new(),
                ducking: ducking.enabled.then(|| Ducking::new(ducking)),
                ducking_timer: None,
                ducking_decoders: std::collections::HashMap::new(),
                relay: Relay::new(app),
                end_timer: None,
                pause_timer: None,
                stop_timer: None,
                resuming: false,
                start_fade_pending: false,
                base_position: 0.0,
                base_packets: 0,
                lyrics_subscribed: false,
                lyrics: None,
                lyrics_index: None,
                lyrics_timer: None,
                skip_track_source: false,
                last_position: 0.0,
                stuck_ms: 0.0,
                last_data_at: 0,
                recovering: false,
                recoveries: 0,
                recovery_position: 0.0,
                destroying: false,
                turn: 0,
                queue_turn: 0,
                seek_turn: 0,
                updating: false,
                seeking: false,
                stopping: false,
                paused_at: None,
                fading,
                app: Arc::clone(app),
            }),
        });
        log!("debug", "Player", "New player created for guild {guild} in session {session_id}");
        player.run(|state| {
            let report = state.json();
            state.emit("PlayerCreatedEvent", json!({"guildId": state.guild, "player": report}));
        });
        player
    }

    pub fn run<R>(&self, act: impl FnOnce(&mut State) -> R) -> R {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let result = act(&mut state);
        state.settle();
        result
    }
}

impl State {
    fn settle(&mut self) {
        while let Some(event) = self.connection.as_mut().and_then(|connection| connection.events.pop_front()) {
            self.on_event(event);
        }
    }

    fn after(&self, milliseconds: f64, act: impl FnOnce(&mut Self) + Send + 'static) -> Timer {
        after(&self.me, js::pause(milliseconds), act)
    }

    fn setting(&self, path: &str) -> &Value {
        self.app.setting(path)
    }

    fn emit(&self, kind: &str, payload: Value) {
        self.app.stats.playback_event(kind);
        let mut event = Map::from_iter([
            (String::from("op"), "event".into()),
            (String::from("type"), kind.into()),
            (String::from("guildId"), self.guild.as_str().into()),
        ]);
        if let Value::Object(payload) = payload {
            event.extend(payload);
        }
        self.outlet.send(js::stringify(&event));
    }

    fn track_json(&self) -> Value {
        self.track.as_ref().map(|track| track.json.clone()).unwrap_or_default()
    }

    fn audio(&self) -> Option<&Resource> {
        self.connection.as_ref()?.audio.as_ref()
    }

    fn packets(&self) -> Option<u64> {
        self.connection.as_ref().map(|connection| connection.statistics.expected)
    }

    fn timescale(&self) -> f64 {
        let own = js::at(&self.filters, "filters");
        let settings = if own.is_null() { &self.filters } else { own };
        let part = |name: &str| js::at(js::at(settings, "timescale"), name).as_f64().unwrap_or(1.0);
        part("speed") * part("rate")
    }

    fn rate(&self) -> f64 {
        self.audio().map_or_else(|| self.timescale(), Resource::rate)
    }

    pub fn position(&self) -> f64 {
        self.position_at(self.rate())
    }

    fn position_at(&self, rate: f64) -> f64 {
        self.position_after(self.packets().unwrap_or(self.base_packets), rate)
    }

    fn position_after(&self, packets: u64, rate: f64) -> f64 {
        self.base_position + packets.saturating_sub(self.base_packets) as f64 * FRAME_MS * rate
    }

    fn rebase(&mut self, position: f64) {
        self.base_position = position;
        self.base_packets = self.packets().unwrap_or_default();
    }

    fn snapshot_position(&mut self) {
        if self.audio().is_some() {
            self.rebase(self.position());
        }
    }

    fn ping(&self) -> i64 {
        self.connection.as_ref().map_or(0, |connection| connection.ping.max(0))
    }

    fn quality(&self) -> Quality {
        Quality::named(self.setting("playback.audio.resamplingQuality").as_str().unwrap_or("fastest"))
    }

    fn report(&self) -> Value {
        json!({
            "time": js::now_ms(),
            "position": number(self.position()),
            "connected": self.status == Status::Connected,
            "ping": self.ping()
        })
    }

    pub fn json(&self) -> Value {
        log!("debug", "Player", "[Action: toJSON] Method invoked for guild {}", self.guild);
        let mut json = json!({"guildId": self.guild, "track": self.track_json(), "volume": number(self.volume)});
        for (name, value) in [("fading", &self.fading), ("crossfade", &self.crossfade)] {
            if !value.is_null() {
                json[name] = value.clone();
            }
        }
        json["loudnessNormalizer"] = self.normalize.into();
        json["paused"] = self.paused.into();
        json["filters"] = self.filters.clone();
        json["state"] = self.report();
        json["voice"] = self.voice.json();
        json
    }

    pub fn is_playing(&self) -> bool {
        self.track.is_some() && !self.paused
    }

    pub fn is_connected(&self) -> bool {
        self.status == Status::Connected
    }

    fn open_connection(&mut self) {
        if self.connection.is_some() || self.destroying {
            return;
        }
        log!(
            "debug",
            "Player",
            "[Connection] Initializing voice connection for guild {} (Session: {})",
            self.guild,
            self.session_id
        );
        let channel = self.voice.channel.as_deref().filter(|channel| !channel.is_empty()).unwrap_or(&self.guild);
        let mode = self.setting("playback.audio.encryption").as_str();
        let mut connection = Connection::new(self.me.clone(), &self.guild, &self.user, channel, mode);
        let threshold = self.setting("playback.trackStuckThresholdMs").as_u64().unwrap_or(10_000);
        connection.stuck_after = Duration::from_millis(threshold.max(LEAST_STUCK_MS) + STUCK_MARGIN_MS);
        self.connection = Some(connection);
    }

    fn wait_for(&mut self, awaited: Awaited) -> Option<oneshot::Receiver<()>> {
        let shown = if awaited == Awaited::Playing { "playerStateChange" } else { "stateChange" };
        if self.connection.is_none() {
            let guild = &self.guild;
            log!("warn", "Player", "waitEvent: Aborted waiting for '{shown}' on guild {guild} (no connection)");
            return None;
        }
        let (sender, receiver) = oneshot::channel();
        self.waiters.push((awaited, sender));
        Some(receiver)
    }

    fn wake(&mut self, happened: &Awaited) {
        let (woken, waiting) = self.waiters.drain(..).partition(|(awaited, _)| awaited == happened);
        self.waiters = waiting;
        for (_, waiter) in woken as Vec<(Awaited, oneshot::Sender<()>)> {
            let _ = waiter.send(());
        }
    }
}

impl Player {
    async fn outlast(&self, playing: bool, receiver: oneshot::Receiver<()>) -> Result<(), Failure> {
        let limit = self.app.setting("playback.eventTimeoutMs").as_u64().unwrap_or(15_000);
        if tokio::time::timeout(Duration::from_millis(limit), receiver).await.is_ok_and(|result| result.is_ok()) {
            return Ok(());
        }
        let shown = if playing { "playerStateChange" } else { "stateChange" };
        log!("warn", "Player", "waitEvent: Timeout waiting for '{shown}' on guild {}", self.guild);
        Err(Failure {
            message: format!("Event {shown} timed out after {limit}ms for guild {}", self.guild),
            cause: playing.then_some("VOICE_STATE_TIMEOUT"),
        })
    }
}
