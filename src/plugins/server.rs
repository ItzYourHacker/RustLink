use std::sync::{Arc, Weak};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rquickjs::function::Async;
use rquickjs::{Ctx, Function, Object};
use serde_json::{Value, json};
use tokio::runtime::Handle;

use super::{Host, commands, hold, modules};
use crate::app::App;
use crate::meanings;
use crate::sources::{Loaded, Want, at_player, info_of};
use crate::{logger, stats};

#[derive(Clone)]
pub struct Bridge {
    pub app: Weak<App>,
    pub runtime: Handle,
}

pub fn unpacked(data: &str) -> Vec<u8> {
    STANDARD.decode(data).unwrap_or_default()
}

pub fn packed(data: &[u8]) -> String {
    STANDARD.encode(data)
}

fn answered(result: Loaded) -> String {
    match result {
        Ok(value) => json!({"value": value}).to_string(),
        Err(reason) => json!({"error": reason}).to_string(),
    }
}

fn read(values: &str) -> Value {
    crate::net::parse_json(values).unwrap_or_default()
}

async fn ask(app: &Arc<App>, name: &str, values: &Value) -> Loaded {
    let at = |index: usize| values.get(index).unwrap_or(&Value::Null);
    let text = |index: usize| at(index).as_str().unwrap_or_default();
    let info = info_of(at(0));
    let sources = &app.sources;
    match name {
        "source.search" => sources.search_on(app, text(0), text(1), text(2)).await,
        "source.resolve" => sources
            .resolve_on(app, text(0), text(1))
            .await
            .unwrap_or_else(|| Err(format!("Source {} not found or does not support resolve", text(0)))),
        "source.chapters" => Ok(sources.chapters(app, &info).await.into()),
        "url" => {
            let want = Want { itag: at(1).as_f64(), refresh: at(2) == true, unchecked: at(3) == true };
            at_player(sources.track_url(app, &info, want, false)).await
        }
        "search" => sources.search(app, text(0), text(1)).await,
        "search.default" => Ok(sources.search_with_default(app, text(0)).await),
        "search.unified" => sources.unified_search(app, text(0)).await,
        "resolve" => sources.resolve(app, text(0)).await,
        "lyrics" => app.lyrics.load(app, &info, at(1).as_str(), at(2) == true).await,
        "meaning" => Ok(meanings::load(app, &info, at(1).as_str().unwrap_or("en")).await),
        "execute" => match app.plugins.host() {
            Some((host, _)) => commands::execute(host, app, text(0), at(1).clone()).await,
            None => Err(String::from("No plugins are loaded.")),
        },
        _ => Err(format!("Unknown request: {name}")),
    }
}

fn state(app: &App, name: &str, values: &Value) -> Value {
    let at = |index: usize| values.get(index).unwrap_or(&Value::Null);
    let text = |index: usize| at(index).as_str().unwrap_or_default();
    let lifetime = at(2).as_i64().unwrap_or_default();
    let planner = &app.route_planner;
    match name {
        "sessions" => {
            let shown = |session: Arc<crate::sessions::Session>| {
                let guilds: Vec<_> = session.players().iter().map(|player| player.guild.clone()).collect();
                json!({"id": session.id, "userId": session.user, "guilds": guilds})
            };
            app.sessions.active().into_iter().map(shown).collect()
        }
        "player" => {
            let player = app.sessions.get(text(0)).and_then(|session| session.player(text(1)));
            player.map(|player| player.run(|state| state.json())).unwrap_or_default()
        }
        "credentials.get" => app.credentials.get(text(0)).unwrap_or_default(),
        "tracks.get" => app.track_cache.get(text(0)).unwrap_or_default(),
        "credentials.set" => {
            app.credentials.set(text(0), at(1).clone(), lifetime);
            Value::Null
        }
        "tracks.set" => {
            app.track_cache.set(text(0), at(1).clone(), lifetime);
            Value::Null
        }
        "route.next" => planner.next_ip().into(),
        "route.ban" => {
            planner.ban(text(0));
            Value::Null
        }
        "route.free" => {
            planner.free(text(0));
            Value::Null
        }
        "route.freeAll" => {
            planner.free_all();
            Value::Null
        }
        "stats" => app.stats.snapshot(),
        "statistics" => stats::payload(app).into(),
        "connection" => app.connection.report(),
        _ => Value::Null,
    }
}

fn post(app: &App, host: &Host, name: &str, values: &Value) {
    let at = |index: usize| values.get(index).unwrap_or(&Value::Null);
    let text = |index: usize| at(index).as_str().unwrap_or_default();
    let id = at(0).as_u64().unwrap_or_default();
    if name == "response.head" {
        if let Some(head) = hold(&host.heads).remove(&id) {
            let _ = head.send(at(1).clone());
        }
        return;
    }
    if name == "session.send" {
        if let Some(session) = app.sessions.get(text(0)) {
            session.send(text(1).to_owned());
        }
        return;
    }
    let socket = hold(&host.sockets).get(&id).cloned();
    let Some(socket) = socket else { return };
    match name {
        "socket.send" if at(2) == true => drop(socket.send_bytes(unpacked(text(1)).into())),
        "socket.send" => socket.send(text(1).to_owned()),
        "socket.close" => {
            let code = at(1).as_u64().and_then(|code| u16::try_from(code).ok()).unwrap_or(1000);
            socket.close(code, text(2));
        }
        "socket.ping" => socket.ping(),
        _ => {}
    }
}

pub fn install(ctx: &Ctx<'_>, bridge: Bridge) -> rquickjs::Result<()> {
    let host = Object::new(ctx.clone())?;
    let log = |level: String, category: String, message: String| {
        if logger::enabled(&level, &category) {
            logger::write(&level, &category, &message);
        }
    };
    host.set("log", Function::new(ctx.clone(), log)?)?;
    host.set("locate", Function::new(ctx.clone(), modules::find)?)?;

    let given = bridge.clone();
    let asked = move |name: String, values: String| {
        let Bridge { app, runtime } = given.clone();
        async move {
            let work = async move {
                let Some(app) = app.upgrade() else { return Err(String::from("The server has stopped.")) };
                ask(&app, &name, &read(&values)).await
            };
            answered(runtime.spawn(work).await.unwrap_or_else(|reason| Err(reason.to_string())))
        }
    };
    host.set("ask", Function::new(ctx.clone(), Async(asked))?)?;

    let given = bridge.clone();
    let looked_up = move |name: String, values: String| {
        let _context = given.runtime.enter();
        let found = given.app.upgrade().map(|app| state(&app, &name, &read(&values)));
        answered(Ok(found.unwrap_or_default()))
    };
    host.set("state", Function::new(ctx.clone(), looked_up)?)?;

    let given = bridge.clone();
    let posted = move |name: String, values: String| {
        let _context = given.runtime.enter();
        if let Some(app) = given.app.upgrade()
            && let Some((host, _)) = app.plugins.host()
        {
            post(&app, host, &name, &read(&values));
        }
    };
    host.set("post", Function::new(ctx.clone(), posted)?)?;

    let given = bridge.clone();
    let known = move |text: String| {
        if let Some(app) = given.app.upgrade() {
            app.plugins.learn(&text);
        }
    };
    host.set("know", Function::new(ctx.clone(), known)?)?;

    let part = move |id: u64, piece: String| {
        let app = bridge.app.upgrade();
        async move {
            match app {
                Some(app) => app.plugins.part(id, &read(&piece)).await,
                None => false,
            }
        }
    };
    host.set("part", Function::new(ctx.clone(), Async(part))?)?;
    ctx.globals().set("__server", host)
}
