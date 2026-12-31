use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};

use super::players::{self, Choice};
use crate::app::App;
use crate::js;
use crate::log;
use crate::sessions::{Groups, Session};
use crate::web::{self, Request, Response};

const BETWEEN_PLAYERS: Duration = Duration::from_millis(35);

fn groups(session: &Session) -> MutexGuard<'_, Groups> {
    session.groups.lock().unwrap_or_else(PoisonError::into_inner)
}

fn ids(value: Option<&Value>, check: fn(&str) -> bool) -> Option<Vec<String>> {
    let Some(value) = value else { return Some(Vec::new()) };
    value.as_array()?.iter().map(|id| id.as_str().filter(|id| check(id)).map(str::to_owned)).collect()
}

fn new_group(body: &Value) -> Option<(String, Vec<String>)> {
    let id = js::at(body, "id").as_str().filter(|id| !id.is_empty())?;
    Some((id.to_owned(), ids(body.get("guildIds"), players::is_guild)?))
}

type Members = (Vec<String>, Vec<String>);

fn members(body: &Value) -> Option<Members> {
    let players = match body.get("players") {
        Some(players) if !players.is_object() => return None,
        players => players,
    };
    let list = |name: &str| players.and_then(|players| players.get(name));
    Some((ids(list("add"), players::is_guild)?, ids(list("remove"), |_| true)?))
}

fn group_patch(body: &Value) -> Option<Members> {
    let is_time = |value: &Value| value.as_f64().is_some_and(|time| time >= 0.0);
    let valid = players::has_valid_changes(body)
        && body.get("track").is_none_or(|track| track.is_null() || track.is_object())
        && body.get("position").is_none_or(is_time);
    valid.then(|| members(body)).flatten()
}

async fn patch(app: &Arc<App>, session: &Session, id: &str, body: &Value, changed: Members) -> Result<Value, String> {
    groups(session).change(id, &changed.0, &changed.1);
    let guilds = groups(session).guilds(id);
    let mut body = body.clone();
    if let Some(body) = body.as_object_mut() {
        body.shift_remove("startTime");
    }
    let choice = Choice::read(js::at(&body, "track"))?;
    let keeps = matches!(choice, Choice::Keep);
    let mut states = Vec::with_capacity(guilds.len());
    for guild in guilds {
        let player = session.permitted_player(app, &guild).await?;
        if matches!(choice, Choice::Stop) {
            players::act(app, session, &player, "stop", json!([])).await;
        }
        if let Some(play) = choice.play(&body, Some(false)) {
            players::act(app, session, &player, "play", json!([play])).await;
        }
        players::change(app, session, &player, &body, keeps, keeps).await;
        players::tune(app, session, &player, &body).await;
        states.push(players::act(app, session, &player, "toJSON", json!([])).await);
        tokio::time::sleep(BETWEEN_PLAYERS).await;
    }
    let mut group = groups(session).json(id).unwrap_or_else(|| json!({}));
    group["players"] = states.into();
    Ok(group)
}

pub async fn handle(app: &Arc<App>, request: &Request, session: &Session, id: &str) -> Response {
    let method = request.method.as_str();
    let missing = format!("Group '{id}' not found.");
    if id.is_empty() {
        return match method {
            "GET" => {
                let list = groups(session).list();
                web::json(request, 200, &list).await
            }
            "POST" => create(request, session).await,
            _ => web::error(request, 405, "Method Not Allowed", "Method Not Allowed", false).await,
        };
    }
    if method == "POST" {
        return web::error(request, 405, "Method Not Allowed", "Method Not Allowed", false).await;
    }
    let group = groups(session).json(id);
    let Some(group) = group else { return web::error(request, 404, "Not Found", &missing, false).await };
    match method {
        "GET" => web::json(request, 200, &group).await,
        "DELETE" => {
            groups(session).delete(id);
            Response::empty(204)
        }
        _ => {
            let Some(changed) = group_patch(&request.body) else {
                return web::error(request, 400, "Bad Request", "Invalid group patch payload.", false).await;
            };
            match patch(app, session, id, &request.body, changed).await {
                Ok(group) => web::json(request, 200, &group).await,
                Err(reason) => {
                    log!("error", "GroupUpdate", "Unhandled error: {reason}");
                    web::error(request, 500, "Internal Server Error", &reason, true).await
                }
            }
        }
    }
}

async fn create(request: &Request, session: &Session) -> Response {
    let Some((id, guilds)) = new_group(&request.body) else {
        let message = "Invalid group creation payload. Required: { id: string, guildIds?: string[] }";
        return web::error(request, 400, "Bad Request", message, false).await;
    };
    let created = {
        let mut groups = groups(session);
        groups.create(&id, guilds).map(|()| groups.json(&id))
    };
    match created {
        Ok(group) => web::json(request, 201, &group).await,
        Err(reason) => web::error(request, 409, "Conflict", &reason, false).await,
    }
}
