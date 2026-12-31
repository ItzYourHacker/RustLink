use std::sync::Arc;

use lazy_regex::regex_captures;
use serde_json::{Value, json};

use super::{Host, hold};
use crate::app::App;
use crate::js;
use crate::log;
use crate::meanings;
use crate::player::{Player, voice_update};
use crate::sessions::{Outlet, Session};
use crate::sources::{Loaded, Want, at_player, info_of};

fn text<'a>(payload: &'a Value, name: &str) -> &'a str {
    js::at(payload, name).as_str().unwrap_or_default()
}

fn place(host: &Host, app: &App, session: &str, guild: &str) -> (Option<Arc<Session>>, Option<Arc<Player>>) {
    let known = app.sessions.get(session);
    let player = known.as_ref().and_then(|session| session.player(guild));
    let player = player.or_else(|| hold(&host.strays).get(&format!("{session}:{guild}")).cloned());
    (known, player)
}

fn create(host: &Host, app: &Arc<App>, payload: &Value) -> Value {
    let (session, guild, user) = (text(payload, "sessionId"), text(payload, "guildId"), text(payload, "userId"));
    if [session, guild, user].iter().any(|value| value.is_empty()) {
        return json!({"created": false, "reason": "Invalid createPlayer payload"});
    }
    let (known, player) = place(host, app, session, guild);
    if player.is_some() {
        return json!({"created": false, "reason": "Player already exists"});
    }
    let player = known.map_or_else(
        || {
            let player = Player::new(app, Arc::new(Outlet::default()), session, user, guild);
            hold(&host.strays).insert(format!("{session}:{guild}"), Arc::clone(&player));
            player
        },
        |session| session.open_player(app, guild),
    );
    if let Some(update) = voice_update(js::at(payload, "voice")) {
        player.run(|state| state.update_voice(update));
    }
    json!({"created": true})
}

fn destroy(host: &Host, app: &App, payload: &Value) -> Value {
    let (session, guild) = (text(payload, "sessionId"), text(payload, "guildId"));
    match place(host, app, session, guild) {
        (_, None) => return json!({"destroyed": false, "reason": "Player not found in worker"}),
        (Some(session), Some(_)) => session.close_player(app, guild),
        (None, Some(player)) => {
            hold(&host.strays).remove(&format!("{session}:{guild}"));
            player.run(|state| state.destroy(false));
        }
    }
    json!({"destroyed": true})
}

async fn restore(host: &Host, app: &Arc<App>, payload: &Value) -> Value {
    let snapshot = js::at(payload, "snapshot");
    if !js::truthy(snapshot) {
        return json!({"restored": false, "reason": "Missing snapshot payload"});
    }
    let (session, guild) = (text(snapshot, "sessionId"), text(snapshot, "guildId"));
    let (position, paused) = (js::at(snapshot, "position"), js::at(snapshot, "isPaused"));
    log!(
        "info",
        "Worker",
        "Restoring player for guild {guild} (session: {session}) (position: {}ms, paused: {})",
        js::to_text(position),
        js::to_text(paused)
    );
    create(host, app, snapshot);
    let Some(player) = place(host, app, session, guild).1 else {
        return json!({"restored": false, "reason": "Missing snapshot payload"});
    };
    let volume = js::at(snapshot, "volume");
    if js::truthy(volume) {
        player.command("volume", &json!([volume])).await;
    }
    let filters = js::at(snapshot, "filters");
    if filters.as_object().is_some_and(|filters| !filters.is_empty()) {
        player.command("setFilters", &json!([filters])).await;
    }
    let mut track = js::at(snapshot, "track").clone();
    if track.is_object() {
        track["startTime"] = position.clone();
        player.command("play", &json!([track])).await;
        if js::truthy(paused) {
            player.command("pause", &json!([true])).await;
        }
    }
    json!({"restored": true})
}

async fn command(host: &Host, app: &App, payload: &Value) -> Value {
    let (session, guild, name) = (text(payload, "sessionId"), text(payload, "guildId"), text(payload, "command"));
    let args = Some(js::at(payload, "args")).filter(|args| args.is_array()).cloned().unwrap_or_else(|| json!([]));
    let done = match place(host, app, session, guild).1 {
        Some(player) => player.command(name, &args).await,
        None => None,
    };
    done.unwrap_or_else(|| {
        let error = format!("Player or command '{name}' not found for guild {guild} (session: {session})");
        json!({"error": error, "playerNotFound": true})
    })
}

async fn tracks(app: &App, identifier: &str) -> Loaded {
    if let Some((_, url)) = regex_captures!(r"^((?:https?|ftts)://\S+)$"i, identifier) {
        return app.sources.resolve(app, url).await;
    }
    match regex_captures!(r"^([A-Za-z0-9]+):([^/\s].*)$"i, identifier) {
        Some((_, "search", query)) => app.sources.unified_search(app, query).await,
        Some((_, source, query)) => app.sources.search(app, source, query).await,
        None => Err(String::from("Invalid identifier")),
    }
}

pub async fn execute(host: &Host, app: &Arc<App>, kind: &str, payload: Value) -> Loaded {
    let Some(payload) = app.plugins.commanded(app, kind, payload).await else {
        return Ok(json!({"intercepted": true}));
    };
    let info = info_of(js::at(&payload, "decodedTrackInfo"));
    let language = js::at(&payload, "language").as_str();
    Ok(match kind {
        "createPlayer" => create(host, app, &payload),
        "destroyPlayer" => destroy(host, app, &payload),
        "restorePlayer" => restore(host, app, &payload).await,
        "playerCommand" => command(host, app, &payload).await,
        "loadTracks" => return tracks(app, text(&payload, "identifier")).await,
        "loadLyrics" => return app.lyrics.load(app, &info, language, false).await,
        "loadMeaning" => meanings::load(app, &info, language.unwrap_or("en")).await,
        "loadChapters" => app.sources.chapters(app, &info).await.into(),
        "getSources" => app.enabled_sources().into(),
        "getTrackUrl" => {
            let want = Want {
                itag: js::at(&payload, "itag").as_f64(),
                refresh: js::at(&payload, "refresh") == true,
                unchecked: js::at(&payload, "unchecked") == true,
            };
            return at_player(app.sources.track_url(app, &info, want, false)).await;
        }
        "updateYoutubeConfig" => match app.sources.youtube(app).await {
            Some(youtube) => {
                let filled = |name| js::at(&payload, name).as_str().filter(|value| !value.is_empty());
                youtube.change_settings(filled("refreshToken"), filled("visitorData")).await;
                json!({"success": true})
            }
            None => json!({"success": false, "reason": "YouTube source not loaded on this worker"}),
        },
        _ => return Err(format!("Unknown command type: {kind}")),
    })
}
