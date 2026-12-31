mod commands;
mod exchange;
pub mod modules;
mod node;
mod server;
pub mod sound;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::Handle;
use tokio::sync::oneshot;

use crate::app::{App, VERSION};
use crate::audio::input::{Output, pipe};
use crate::js;
use crate::log;
use crate::player::Player;
use crate::scripting::Engine;
use crate::sources::{Audio, Loaded, plain_info};
use crate::streams::{AudioStream, StreamRequest};
use crate::websocket::Socket;

pub use exchange::Exchange;
pub use server::packed;

const SCRIPTS: &[&str] =
    &[include_str!("../../assets/scripts/modules.js"), include_str!("../../assets/scripts/plugins.js")];
const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

const INTERCEPTED: [&str; 11] = [
    "play",
    "preload",
    "clearNextTrack",
    "stop",
    "pause",
    "seek",
    "volume",
    "setFilters",
    "setFading",
    "setCrossfade",
    "updateVoice",
];

#[derive(Clone, Default, Deserialize)]
pub struct Route {
    pub method: Option<String>,
    path: String,
}

#[derive(Clone, Default, Deserialize)]
pub struct CustomFilter {
    pub name: String,
    pub priority: f64,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Known {
    hooks: HashSet<String>,
    plugins: Vec<Value>,
    routes: Vec<Route>,
    middlewares: usize,
    track_modifiers: usize,
    ws_interceptors: usize,
    player_interceptors: usize,
    worker_interceptors: usize,
    audio_interceptors: usize,
    filters: Vec<CustomFilter>,
    sources: HashMap<String, Added>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Added {
    names: HashSet<String>,
    terms: HashSet<String>,
    patterns: usize,
}

struct Host {
    engine: Engine,
    known: RwLock<Arc<Known>>,
    next: AtomicU64,
    heads: Mutex<HashMap<u64, oneshot::Sender<Value>>>,
    pipes: Mutex<HashMap<u64, Output>>,
    sockets: Mutex<HashMap<u64, Socket>>,
    strays: Mutex<HashMap<String, Arc<Player>>>,
}

#[derive(Default)]
pub struct Plugins(OnceLock<Host>);

fn announce(context: &str) {
    log!("info", "PluginManager", "Initializing plugins in {context} context...");
    if let Err(reason) = std::fs::create_dir_all("plugins") {
        log!("warn", "PluginManager", "Cannot create the plugins folder: {reason}");
    }
    log!("info", "PluginManager", "Plugins processed for {context}.");
}

fn hold<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Host {
    fn known(&self) -> Arc<Known> {
        Arc::clone(&self.known.read().unwrap_or_else(PoisonError::into_inner))
    }

    fn id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }
}

impl Plugins {
    fn host(&self) -> Option<(&Host, Arc<Known>)> {
        self.0.get().map(|host| (host, host.known()))
    }

    pub async fn start(&self, app: &App) {
        let configured = app.setting("plugins").as_array().is_some_and(|list| !list.is_empty());
        if !configured {
            announce("master");
            return;
        }
        let bridge = server::Bridge { app: app.handle(), runtime: Handle::current() };
        let clients = match app.net.plain_clients() {
            Ok(clients) => clients,
            Err(reason) => return log!("error", "PluginManager", "Failed to start plugins: {reason}"),
        };
        let setup = move |ctx: &rquickjs::Ctx<'_>| {
            node::install(ctx, clients)?;
            server::install(ctx, bridge)
        };
        let engine = match Engine::start("plugins", SCRIPTS, Some(Box::new(setup))) {
            Ok(engine) => engine,
            Err(reason) => return log!("error", "PluginManager", "Failed to start plugins: {reason}"),
        };
        let host = self.0.get_or_init(|| Host {
            engine,
            known: RwLock::default(),
            next: AtomicU64::new(1),
            heads: Mutex::default(),
            pipes: Mutex::default(),
            sockets: Mutex::default(),
            strays: Mutex::default(),
        });
        let about = json!({
            "options": app.config,
            "about": {
                "version": VERSION,
                "git": {"branch": app.git.branch, "commit": app.git.commit, "commitTime": app.git.commit_time}
            },
            "clustered": app.cluster_enabled,
            "specialized": app.has_source_worker()
        });
        if let Err(failure) = host.engine.call("__plugins.start", json!([about])).await {
            log!("error", "PluginManager", "Failed to start plugins: {}", failure.message);
        }
    }

    pub async fn follow(&self, app: &App) {
        let Some((host, _)) = self.host() else {
            return announce(if app.cluster_enabled { "voice-worker" } else { "worker" });
        };
        let (names, terms) = app.sources.names(app).await;
        if let Err(failure) = host.engine.call("__plugins.follow", json!([{"names": names, "terms": terms}])).await {
            log!("error", "PluginManager", "Failed to load plugins: {}", failure.message);
        }
    }

    fn learn(&self, text: &str) {
        let Some(host) = self.0.get() else { return };
        match serde_json::from_str::<Known>(text) {
            Ok(known) => *host.known.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(known),
            Err(reason) => log!("error", "PluginManager", "Unreadable plugin summary: {reason}"),
        }
    }

    pub async fn shutdown(&self) {
        let Some((host, _)) = self.host() else { return };
        let _ = tokio::time::timeout(SHUTDOWN_WAIT, host.engine.call("__plugins.shutdown", json!([]))).await;
    }

    pub fn list(&self) -> Vec<Value> {
        self.host().map(|(_, known)| known.plugins.clone()).unwrap_or_default()
    }

    pub fn hook(&self, place: &str, name: &str, values: impl FnOnce() -> Value) {
        if let Some((host, known)) = self.host()
            && known.hooks.contains(&format!("{place}.{name}"))
        {
            host.engine.post("__plugins.hook", &json!([place, name, values()]));
        }
    }

    pub fn route(&self, path: &str) -> Option<Route> {
        let (_, known) = self.host()?;
        known.routes.iter().find(|route| route.path == path).cloned()
    }

    pub async fn intercepted(
        &self,
        app: &App,
        session: &str,
        guild: &str,
        command: &str,
        args: Value,
    ) -> Result<Value, Value> {
        let Some((host, known)) = self.host() else { return Ok(args) };
        let mut args = args;
        if known.player_interceptors > 0 && INTERCEPTED.contains(&command) {
            let given = json!([command, guild, args]);
            match host.engine.call("__plugins.playerCommand", given).await {
                Ok(reply) if reply["handled"] == true => return Err(reply["result"].clone()),
                Ok(reply) => args = reply["values"].clone(),
                Err(failure) => log!("error", "PlayerManager", "Interceptor error for {command}: {}", failure.message),
            }
        }
        let payload = json!({"sessionId": session, "guildId": guild, "command": command, "args": args});
        match self.commanded(app, "playerCommand", payload).await {
            Some(payload) => Ok(payload["args"].clone()),
            None => Err(json!({"intercepted": true})),
        }
    }

    pub async fn commanded(&self, app: &App, kind: &str, payload: Value) -> Option<Value> {
        let Some((host, known)) = self.host().filter(|_| app.cluster_enabled) else { return Some(payload) };
        self.hook(
            "playing",
            "onIPCMessage",
            || json!([{"type": kind, "requestId": host.id().to_string(), "payload": payload}]),
        );
        if known.worker_interceptors == 0 {
            return Some(payload);
        }
        match host.engine.call("__plugins.workerCommand", json!([kind, payload])).await {
            Ok(reply) if reply["blocked"] == true => None,
            Ok(reply) => Some(reply["payload"].clone()),
            Err(failure) => {
                log!("error", "Worker", "Interceptor error: {}", failure.message);
                Some(payload)
            }
        }
    }

    pub fn connected(&self, socket: &Socket, client: &Value, previous: Option<&str>) -> Option<u64> {
        let (host, known) = self.host()?;
        let hooks = ["onWebSocketConnect", "onWebSocketMessage", "onWebSocketClose"];
        let wanted =
            known.ws_interceptors > 0 || hooks.iter().any(|name| known.hooks.contains(&format!("front.{name}")));
        if !wanted {
            return None;
        }
        let id = host.id();
        hold(&host.sockets).insert(id, socket.clone());
        host.engine.post("__plugins.connect", &json!([id, client, previous]));
        Some(id)
    }

    pub fn heard(&self, id: u64, data: &Value, is_binary: bool) {
        if let Some((host, _)) = self.host() {
            host.engine.post("__plugins.message", &json!([id, data, is_binary]));
        }
    }

    pub fn disconnected(&self, id: u64, code: u16, reason: &str) {
        if let Some((host, _)) = self.host() {
            hold(&host.sockets).remove(&id);
            host.engine.post("__plugins.disconnect", &json!([id, code, reason]));
        }
    }

    fn added(&self, place: &str, test: impl Fn(&Added) -> bool) -> bool {
        self.host().is_some_and(|(_, known)| known.sources.get(place).is_some_and(test))
    }

    pub fn has_source(&self, place: &str, name: &str) -> bool {
        self.added(place, |added| added.names.contains(name))
    }

    pub fn has_term(&self, place: &str, term: &str) -> bool {
        self.added(place, |added| added.terms.contains(term))
    }

    async fn asked(&self, path: &str, values: Value) -> Loaded {
        let Some((host, _)) = self.host() else { return Err(String::from("No plugins are loaded.")) };
        host.engine.call(path, values).await.map_err(|failure| failure.message)
    }

    pub async fn matching(&self, place: &str, url: &str, ahead: bool) -> Option<String> {
        if !self.added(place, |added| added.patterns > 0) {
            return None;
        }
        let found = self.asked("__plugins.match", json!([place, url, ahead])).await.ok()?;
        found.as_str().map(str::to_owned)
    }

    pub async fn search(&self, place: &str, term: &str, query: &str, kind: &str) -> Loaded {
        self.asked("__plugins.search", json!([place, term, query, kind])).await
    }

    pub async fn source(&self, place: &str, name: &str, method: &str, values: &[Value]) -> Loaded {
        let mut given = vec![json!(place), json!(name), json!(method)];
        given.extend_from_slice(values);
        self.asked("__plugins.source", given.into()).await
    }

    pub async fn audio(&self, place: &str, request: StreamRequest<'_>) -> Audio {
        let Some((host, _)) = self.host() else { return Err(String::from("No plugins are loaded.")) };
        let (output, feed) = pipe(Handle::current());
        let id = host.id();
        hold(&host.pipes).insert(id, output);
        let mut data = if request.data.is_object() { request.data.clone() } else { json!({}) };
        if request.start > 0.0 {
            data["startTime"] = crate::track::number(request.start);
            data["position"] = crate::track::number(request.start);
        }
        let track = plain_info(request.track);
        let values = json!([place, id, request.track.source_name, track, request.url, request.protocol, data]);
        match self.asked("__plugins.listen", values).await {
            Ok(kind) => Ok(AudioStream::new(feed, kind.as_str().map(str::to_owned))),
            Err(reason) => {
                hold(&host.pipes).remove(&id);
                Err(reason)
            }
        }
    }

    async fn part(&self, id: u64, piece: &Value) -> bool {
        let Some(host) = self.0.get() else { return false };
        let output = hold(&host.pipes).get(&id).cloned();
        let Some(output) = output else { return false };
        if let Some(reason) = js::at(piece, "broken").as_str() {
            output.fail(reason.to_owned()).await;
        } else if let Some(data) = js::at(piece, "data").as_str() {
            let data = server::unpacked(data);
            if output.give(data.into()).await {
                return true;
            }
        }
        hold(&host.pipes).remove(&id);
        false
    }
}
