use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use indexmap::{IndexMap, IndexSet};
use rand::Rng;
use rand::distr::Alphabetic;
use serde_json::{Value, json};

use crate::app::App;
use crate::js;
use crate::log;
use crate::player::{Player, State, Timer};
use crate::stats;
use crate::websocket::Socket;

const HEARTBEAT: Duration = Duration::from_secs(45);
const METRICS_INTERVAL_MS: u64 = 5000;
const DEFAULT_TIMEOUT_SECONDS: f64 = 60.0;
const NORMAL_CLOSURE: u16 = 1000;
pub const PLAYER_NOT_FOUND: &str = "Player not found.";

fn hold<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct Line {
    socket: Option<Socket>,
    held: Vec<String>,
    paused: bool,
    resuming: bool,
}

#[derive(Default)]
pub struct Outlet(Mutex<Line>);

impl Outlet {
    pub fn send(&self, text: String) {
        let mut line = hold(&self.0);
        if line.paused && line.resuming {
            line.held.push(text);
        } else if let Some(socket) = &line.socket {
            socket.send(text);
        }
    }
}

pub struct Client {
    pub name: String,
    pub version: Option<String>,
}

impl Client {
    pub fn parse(agent: &str) -> Option<Self> {
        let core = js::trim(agent).split(' ').next().unwrap_or_default();
        let mut parts = core.split('/');
        let name = parts.next().filter(|name| !name.is_empty())?.to_owned();
        let version = parts.next().filter(|version| !version.is_empty()).map(str::to_owned);
        Some(Self { name, version })
    }

    fn tag(&self) -> String {
        let version = self.version.as_ref().map(|version| format!("/\x1b[32mv{version}\x1b[0m")).unwrap_or_default();
        format!("\x1b[36m{}\x1b[0m{version}", self.name)
    }
}

#[derive(Default)]
pub struct Groups(IndexMap<String, Group>);

struct Group {
    guilds: IndexSet<String>,
    created_at: i64,
}

impl Groups {
    pub fn create(&mut self, id: &str, guilds: Vec<String>) -> Result<(), String> {
        if self.0.contains_key(id) {
            return Err(format!("Group '{id}' already exists"));
        }
        log!("debug", "GroupManager", "Group '{id}' created with {} player(s)", guilds.len());
        let group = Group { guilds: guilds.into_iter().collect(), created_at: js::now_ms() };
        self.0.insert(id.to_owned(), group);
        Ok(())
    }

    pub fn delete(&mut self, id: &str) -> bool {
        let existed = self.0.shift_remove(id).is_some();
        if existed {
            log!("debug", "GroupManager", "Group '{id}' deleted");
        }
        existed
    }

    pub fn change(&mut self, id: &str, add: &[String], remove: &[String]) {
        let Some(group) = self.0.get_mut(id) else { return };
        for guild in add {
            group.guilds.insert(guild.clone());
            let size = group.guilds.len();
            log!("debug", "GroupManager", "Added guild {guild} to group '{id}' ({size} member(s))");
        }
        for guild in remove {
            group.guilds.shift_remove(guild);
            let size = group.guilds.len();
            log!("debug", "GroupManager", "Removed guild {guild} from group '{id}' ({size} member(s))");
        }
    }

    pub fn guilds(&self, id: &str) -> Vec<String> {
        self.0.get(id).map(|group| group.guilds.iter().cloned().collect()).unwrap_or_default()
    }

    pub fn json(&self, id: &str) -> Option<Value> {
        self.0.get(id).map(|group| json!({"id": id, "guildIds": self.guilds(id), "createdAt": group.created_at}))
    }

    pub fn list(&self) -> Vec<Value> {
        self.0.keys().filter_map(|id| self.json(id)).collect()
    }
}

pub struct Session {
    pub id: String,
    pub user: String,
    outlet: Arc<Outlet>,
    players: Mutex<IndexMap<String, Arc<Player>>>,
    pub groups: Mutex<Groups>,
    timeout: Mutex<f64>,
    expiry: Mutex<Option<Timer>>,
}

impl Session {
    pub fn change(&self, resuming: Option<bool>, timeout: Option<f64>) -> (bool, f64) {
        let mut line = hold(&self.outlet.0);
        line.resuming = resuming.unwrap_or(line.resuming);
        let mut seconds = hold(&self.timeout);
        *seconds = timeout.unwrap_or(*seconds);
        (line.resuming, *seconds)
    }

    pub fn send(&self, text: String) {
        if let Some(socket) = self.socket() {
            socket.send(text);
        }
    }

    pub fn players(&self) -> Vec<Arc<Player>> {
        hold(&self.players).values().cloned().collect()
    }

    pub fn player(&self, guild: &str) -> Option<Arc<Player>> {
        hold(&self.players).get(guild).cloned()
    }

    pub fn find(&self, guild: &str) -> Result<Arc<Player>, String> {
        self.player(guild).ok_or_else(|| String::from(PLAYER_NOT_FOUND))
    }

    pub fn open_player(&self, app: &Arc<App>, guild: &str) -> Arc<Player> {
        let mut players = hold(&self.players);
        let create = || {
            let player = Player::new(app, Arc::clone(&self.outlet), &self.id, &self.user, guild);
            app.plugins.hook("front", "onPlayerCreate", || json!([guild, self.id, {"created": true}]));
            player
        };
        Arc::clone(players.entry(guild.to_owned()).or_insert_with(create))
    }

    pub async fn permitted_player(&self, app: &Arc<App>, guild: &str) -> Result<Arc<Player>, String> {
        if let Some(player) = self.player(guild) {
            return Ok(player);
        }
        let payload = json!({"sessionId": self.id, "guildId": guild, "userId": self.user});
        match app.plugins.commanded(app, "createPlayer", payload).await {
            Some(_) => Ok(self.open_player(app, guild)),
            None => Err(String::from(PLAYER_NOT_FOUND)),
        }
    }

    pub fn repaired_player(&self, app: &Arc<App>, guild: &str) -> Arc<Player> {
        self.player(guild).unwrap_or_else(|| {
            log!("warn", "PlayerManager", "Repairing missing cluster player for guild {guild} (session: {})", self.id);
            self.open_player(app, guild)
        })
    }

    pub fn close_player(&self, app: &App, guild: &str) {
        let player = hold(&self.players).shift_remove(guild);
        if let Some(player) = player {
            player.run(|state| state.destroy(!app.cluster_enabled));
            app.plugins.hook("front", "onPlayerDestroy", || json!([guild, self.id]));
        }
    }

    fn socket(&self) -> Option<Socket> {
        hold(&self.outlet.0).socket.clone()
    }

    fn end(&self, app: &App) {
        log!("debug", "SessionManager", "Destroying session {} and its players.", self.id);
        *hold(&self.expiry) = None;
        for player in self.players() {
            self.close_player(app, &player.guild);
        }
        *hold(&self.groups) = Groups::default();
    }
}

#[derive(Default)]
struct Tables {
    active: IndexMap<String, Arc<Session>>,
    resumable: IndexMap<String, Arc<Session>>,
}

#[derive(Default)]
pub struct Sessions(Mutex<Tables>);

#[derive(Default)]
pub struct Activity {
    pub players: u64,
    pub playing: u64,
    pub voices: u64,
    pub sent: u64,
    pub lost: u64,
    pub expected: u64,
}

impl Sessions {
    pub fn get(&self, id: &str) -> Option<Arc<Session>> {
        let tables = hold(&self.0);
        tables.active.get(id).or_else(|| tables.resumable.get(id)).cloned()
    }

    pub fn is_resumable(&self, id: &str) -> bool {
        hold(&self.0).resumable.contains_key(id)
    }

    pub fn active(&self) -> Vec<Arc<Session>> {
        hold(&self.0).active.values().cloned().collect()
    }

    pub fn counts(&self) -> (usize, usize) {
        let tables = hold(&self.0);
        (tables.active.len(), tables.resumable.len())
    }

    fn all(&self) -> Vec<Arc<Session>> {
        let tables = hold(&self.0);
        tables.active.values().chain(tables.resumable.values()).cloned().collect()
    }

    pub fn player(&self, guild: &str) -> Option<Arc<Player>> {
        self.active().iter().find_map(|session| session.player(guild))
    }

    pub fn activity(&self) -> Activity {
        let mut activity = Activity::default();
        for player in self.all().iter().flat_map(|session| session.players()) {
            player.run(|state| {
                activity.players += 1;
                activity.voices += u64::from(state.connection.is_some());
                if state.is_playing() {
                    activity.playing += 1;
                    let statistics = state.connection.as_ref().map(|voice| voice.statistics).unwrap_or_default();
                    activity.sent += statistics.sent;
                    activity.lost += statistics.lost;
                    activity.expected += statistics.expected;
                }
            });
        }
        activity
    }

    fn create(&self, socket: Socket, user: &str) -> Arc<Session> {
        let id: String = rand::rng().sample_iter(Alphabetic).take(16).map(char::from).collect();
        log!("debug", "SessionManager", "New session created with ID {id}");
        let line = Line { socket: Some(socket), ..Line::default() };
        let session = Arc::new(Session {
            id: id.clone(),
            user: user.to_owned(),
            outlet: Arc::new(Outlet(Mutex::new(line))),
            players: Mutex::default(),
            groups: Mutex::default(),
            timeout: Mutex::new(DEFAULT_TIMEOUT_SECONDS),
            expiry: Mutex::default(),
        });
        hold(&self.0).active.insert(id, Arc::clone(&session));
        session
    }

    fn resume(&self, id: &str, socket: &Socket) -> Option<Arc<Session>> {
        let mut tables = hold(&self.0);
        let session = tables.resumable.shift_remove(id)?;
        log!("info", "SessionManager", "Resuming session {id}.");
        *hold(&session.expiry) = None;
        socket.send(ready(id, true));
        let mut line = hold(&session.outlet.0);
        std::mem::take(&mut line.held).into_iter().for_each(|event| socket.send(event));
        line.socket = Some(socket.clone());
        line.paused = false;
        drop(line);
        tables.active.insert(id.to_owned(), Arc::clone(&session));
        Some(session)
    }

    fn pause(&self, app: &Arc<App>, session: &Arc<Session>) {
        let mut tables = hold(&self.0);
        if tables.active.shift_remove(&session.id).is_none() {
            return;
        }
        let seconds = *hold(&session.timeout);
        let (id, shown) = (session.id.clone(), js::number_to_string(seconds));
        log!("info", "SessionManager", "Pausing session {id} for resuming (timeout: {shown}s).");
        let mut line = hold(&session.outlet.0);
        line.paused = true;
        line.socket = None;
        drop(line);
        tables.resumable.insert(id.clone(), Arc::clone(session));
        let app = Arc::clone(app);
        let wait = Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX);
        let expiry = tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            let expired = hold(&app.sessions.0).resumable.shift_remove(&id);
            if let Some(session) = expired {
                log!("info", "SessionManager", "Session {id} resume timeout expired after {shown}s. Destroying.");
                session.end(&app);
            }
        });
        *hold(&session.expiry) = Some(Timer::of(&expiry));
    }

    pub fn close_all(&self, app: &App) {
        let sessions = self.all();
        *hold(&self.0) = Tables::default();
        let mut closed = 0;
        for session in sessions {
            if let Some(socket) = session.socket() {
                socket.close(NORMAL_CLOSURE, "Server shutdown");
                closed += 1;
            }
            session.end(app);
        }
        log!("info", "WebSocket", "Closed {closed} WebSocket connection(s) successfully");
    }
}

fn ready(id: &str, resumed: bool) -> String {
    js::stringify(&json!({"op": "ready", "resumed": resumed, "sessionId": id}))
}

fn note_connections(app: &App) {
    app.stats.metrics.set("rustlink_websocket_connections", &[], app.sessions.active().len() as f64);
}

pub fn connect(app: &Arc<App>, socket: &Socket, client: &Client, user: &str, previous: Option<&str>) -> Arc<Session> {
    let resumed = previous.and_then(|id| app.sessions.resume(id, socket));
    let session = match resumed {
        Some(session) => {
            log!("info", "Server", "{} resumed session: {}", client.tag(), session.id);
            app.stats.metrics.increment("rustlink_session_resumes_total", &[&client.name, "true"]);
            for player in session.players() {
                player.run(State::send_update);
            }
            session
        }
        None => {
            if let Some(id) = previous {
                log!(
                    "warn",
                    "Server",
                    "Session-ID \"{id}\" from {} is invalid or expired. Creating new session.",
                    client.name
                );
            }
            let session = app.sessions.create(socket.clone(), user);
            socket.send(ready(&session.id, false));
            session
        }
    };
    note_connections(app);
    session
}

pub fn disconnect(app: &Arc<App>, session: &Arc<Session>, client: &Client, code: u16, reason: &str) {
    log!("info", "Server", "{} disconnected (code: {code}, reason: {reason})", client.tag());
    let resuming = hold(&session.outlet.0).resuming;
    if resuming {
        app.sessions.pause(app, session);
    } else {
        log!("debug", "SessionManager", "Shutting down session {}.", session.id);
        let removed = hold(&app.sessions.0).active.shift_remove(&session.id);
        if let Some(session) = removed {
            session.end(app);
        }
    }
    note_connections(app);
}

fn update_players(app: &App, zombie_after: i64) {
    let now = js::now_ms();
    for player in app.sessions.all().iter().flat_map(|session| session.players()) {
        player.run(|state| {
            if !state.is_playing() || state.connection.is_none() {
                return;
            }
            if state.is_connected() && state.is_silent_since(now, zombie_after) {
                log!("warn", "Player", "Player for guild {} detected as zombie (no stream data).", state.guild);
                state.announce_silence(zombie_after);
            }
            state.send_update();
        });
    }
}

fn broadcast_stats(app: &App) {
    let payload = stats::refresh(app);
    let mut message = serde_json::Map::from_iter([(String::from("op"), "stats".into())]);
    message.extend(payload);
    let message = js::stringify(&message);
    app.sessions.active().iter().for_each(|session| session.send(message.clone()));
}

pub async fn watch(app: Arc<App>) {
    let milliseconds = |name: &str, usual: u64| {
        let value = js::at(app.setting("playback"), name).as_u64().unwrap_or(usual);
        Duration::from_millis(value.max(1))
    };
    let mut players = tokio::time::interval(milliseconds("playerUpdateInterval", 5000));
    let every = milliseconds("statsUpdateInterval", 30_000);
    let metrics = app.enabled("api.metrics.enabled").then_some(Duration::from_millis(METRICS_INTERVAL_MS));
    let mut stats = tokio::time::interval(metrics.unwrap_or(every));
    let mut heartbeat = tokio::time::interval(HEARTBEAT);
    let zombie_after = js::at(app.setting("playback"), "zombieThresholdMs").as_i64().unwrap_or(60_000);
    for timer in [&mut players, &mut stats, &mut heartbeat] {
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        timer.tick().await;
    }
    let mut last_broadcast: Option<tokio::time::Instant> = None;
    loop {
        tokio::select! {
            _ = players.tick() => update_players(&app, zombie_after),
            now = stats.tick() => {
                if last_broadcast.is_none_or(|last| now - last >= every) {
                    broadcast_stats(&app);
                    last_broadcast = Some(now);
                } else {
                    stats::refresh(&app);
                }
            }
            _ = heartbeat.tick() => {
                app.sessions.active().iter().filter_map(|session| session.socket()).for_each(|socket| socket.ping());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_names_are_split_like_the_original() {
        let client = Client::parse(" lavalink.py/5.11.1 (extra) ").map(|client| (client.name, client.version));
        assert_eq!(client, Some((String::from("lavalink.py"), Some(String::from("5.11.1")))));
        assert_eq!(Client::parse("bot").map(|client| client.version), Some(None));
        assert!(Client::parse("  ").is_none());
        assert!(Client::parse("/1").is_none());
    }

    #[test]
    fn events_wait_for_a_resuming_client_and_are_dropped_otherwise() {
        let outlet = Outlet(Mutex::new(Line { paused: true, resuming: true, ..Line::default() }));
        outlet.send(String::from("kept"));
        hold(&outlet.0).resuming = false;
        outlet.send(String::from("lost"));
        assert_eq!(hold(&outlet.0).held, ["kept"]);
    }

    #[test]
    fn groups_keep_their_order() -> Result<(), String> {
        let mut groups = Groups::default();
        groups.create("a", vec![String::from("1"), String::from("2")])?;
        assert_eq!(groups.create("a", Vec::new()), Err(String::from("Group 'a' already exists")));
        groups.change("a", &[String::from("3"), String::from("1")], &[String::from("2")]);
        assert_eq!(groups.guilds("a"), ["1", "3"]);
        assert!(groups.delete("a") && groups.json("a").is_none());
        Ok(())
    }
}
