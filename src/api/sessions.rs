use std::sync::Arc;

use serde_json::{Value, json};

use super::{groups, players};
use crate::app::App;
use crate::js;
use crate::log;
use crate::sessions::Session;
use crate::track::number;
use crate::web::{self, Request, Response};

const NO_SESSION: &str = "The provided sessionId doesn't exist.";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Route<'a> {
    Session,
    Groups(&'a str),
    Players(&'a str),
    SponsorBlock(&'a str),
    Lyrics(&'a str),
    Mixes(&'a str),
    Mix(&'a str, &'a str),
}

impl Route<'_> {
    fn methods(self) -> &'static [&'static str] {
        match self {
            Self::Session => &["PATCH"],
            Self::Groups(_) => &["GET", "POST", "PATCH", "DELETE"],
            Self::Players(_) => &["GET", "DELETE", "PATCH"],
            Self::SponsorBlock(_) => &["GET", "POST", "PATCH", "DELETE"],
            Self::Lyrics(_) => &["POST", "DELETE"],
            Self::Mixes(_) => &["GET", "POST"],
            Self::Mix(..) => &["PATCH", "DELETE"],
        }
    }

    fn guild(self) -> Option<String> {
        match self {
            Self::SponsorBlock(guild) | Self::Lyrics(guild) | Self::Mixes(guild) | Self::Mix(guild, _) => {
                Some(guild.to_owned())
            }
            _ => None,
        }
    }
}

fn route(path: &str) -> Option<(&str, Route<'_>)> {
    let rest = path.strip_prefix("/v4/sessions/")?;
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let parts: Vec<&str> = rest.split('/').collect();
    let named = |part: &&str| {
        !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    };
    if !parts.iter().all(named) {
        return None;
    }
    let (session, parts) = parts.split_first()?;
    let route = match *parts {
        ["players", guild, "lyrics", "subscribe"] | ["players", guild, "lyrics", "subscribe", _] => {
            Route::Lyrics(guild)
        }
        ["players", guild, "sponsorblock"] | ["players", guild, "sponsorblock", _] => Route::SponsorBlock(guild),
        ["players", guild, "mix", id] | ["players", guild, "mix", id, _] => Route::Mix(guild, id),
        ["players", guild, "mix"] => Route::Mixes(guild),
        ["players"] => Route::Players(""),
        ["players", guild] => Route::Players(guild),
        ["groups"] => Route::Groups(""),
        ["groups", id] => Route::Groups(id),
        [] | [_] => Route::Session,
        _ => return None,
    };
    Some((session, route))
}

pub async fn handle(app: &Arc<App>, request: &Request) -> Option<Response> {
    let (id, route) = route(request.path())?;
    if !route.methods().contains(&request.method.as_str()) {
        return Some(web::method_not_allowed(request, route.methods()).await);
    }
    let bad_guild = match route {
        Route::Players(guild) => !guild.is_empty() && !players::is_guild(guild),
        _ => route.guild().is_some_and(|guild| !players::is_guild(&guild)),
    };
    if bad_guild {
        if matches!(route, Route::Players(_)) {
            log!("warn", "PlayerUpdate", "Invalid path parameters: Invalid path parameters");
        }
        let trace = !matches!(route, Route::Players(_));
        return Some(web::error(request, 400, "Bad Request", "Invalid path parameters", trace).await);
    }
    Some(match (app.sessions.get(id), route) {
        (Some(session), Route::Session) => session_patch(request, &session).await,
        (Some(session), Route::Players(guild)) => players::handle(app, request, &session, guild).await,
        (Some(session), Route::Groups(group)) => groups::handle(app, request, &session, group).await,
        (None, Route::Session | Route::Players(_) | Route::Groups(_)) => {
            web::error(request, 404, "Not Found", NO_SESSION, false).await
        }
        (session, Route::SponsorBlock(guild)) => sponsor_block(app, request, session.as_deref(), guild).await,
        (session, Route::Lyrics(guild)) => lyrics(app, request, session.as_deref(), guild).await,
        (session, Route::Mixes(guild)) => mixes(app, request, session.as_deref(), guild).await,
        (session, Route::Mix(guild, mix)) => one_mix(app, request, session.as_deref(), guild, mix).await,
    })
}

async fn no_session(request: &Request) -> Response {
    web::error(request, 404, "Session not found", "Session not found", false).await
}

async fn invalid(request: &Request) -> Response {
    web::error(request, 400, "Bad Request", "Invalid parameters", true).await
}

async fn session_patch(request: &Request, session: &Session) -> Response {
    let body = &request.body;
    let resuming = body.get("resuming");
    let timeout = body.get("timeout");
    let valid = body.is_object()
        && resuming.is_none_or(Value::is_boolean)
        && timeout.is_none_or(|timeout| timeout.as_f64().is_some_and(|timeout| timeout >= 0.0));
    if !valid {
        let message = "Invalid PATCH payload";
        log!("warn", "Session", "Invalid PATCH payload for session {}: {message}", session.id);
        return web::error(request, 400, "Bad Request", message, false).await;
    }
    log!("debug", "Session", "Received PATCH for session {}:", session.id);
    let (resuming, timeout) = session.change(resuming.and_then(Value::as_bool), timeout.and_then(Value::as_f64));
    log!("debug", "Session", "Updated session {}:", session.id);
    web::json(request, 200, &json!({"resuming": resuming, "timeout": number(timeout)})).await
}

async fn sponsor_block(app: &Arc<App>, request: &Request, session: Option<&Session>, guild: &str) -> Response {
    let refuse = |status, title, message: String| async move {
        web::error_at(request, status, title, &message, &request.target, false).await
    };
    let Some(session) = session else { return refuse(404, "Not Found", NO_SESSION.to_owned()).await };
    let body = &request.body;
    let shown = match request.method.as_str() {
        "GET" => session.find(guild).map(|player| player.run(|state| state.sponsor())),
        "PATCH" => {
            if !body.is_object() {
                return refuse(400, "Bad Request", String::from("Invalid body")).await;
            }
            let player = session.repaired_player(app, guild);
            players::act(app, session, &player, "updateSponsorBlock", json!([body])).await;
            Ok(player.run(|state| state.sponsor()))
        }
        "POST" => {
            let Some(segments) = js::at(body, "segments").as_array() else {
                return refuse(400, "Bad Request", String::from("Invalid segments array")).await;
            };
            let player = session.repaired_player(app, guild);
            players::act(app, session, &player, "setSponsorBlockSegments", json!([segments])).await;
            Ok(player.run(|state| state.sponsor()))
        }
        _ => {
            let player = session.repaired_player(app, guild);
            players::act(app, session, &player, "clearSponsorBlock", json!([])).await;
            return Response::empty(204);
        }
    };
    match shown {
        Ok(shown) => web::json(request, 200, &shown).await,
        Err(reason) => refuse(404, "Not Found", reason).await,
    }
}

async fn lyrics(app: &Arc<App>, request: &Request, session: Option<&Session>, guild: &str) -> Response {
    let Some(session) = session else { return no_session(request).await };
    if request.method == http::Method::DELETE {
        let player = session.repaired_player(app, guild);
        players::act(app, session, &player, "unsubscribeLyrics", json!([])).await;
        return Response::empty(204);
    }
    let skip = match request.query("skipTrackSource").as_deref() {
        None | Some("false") => false,
        Some("true") => true,
        Some(_) => return invalid(request).await,
    };
    let player = session.repaired_player(app, guild);
    players::act(app, session, &player, "subscribeLyrics", json!([skip])).await;
    Response::empty(204)
}

fn new_mix(body: &Value) -> Option<(&Value, Option<f64>)> {
    let track = Some(js::at(body, "track")).filter(|track| track.is_object())?;
    let volume = match body.get("volume") {
        Some(volume) => Some(volume.as_f64().filter(|volume| (0.0..=1.0).contains(volume))?),
        None => None,
    };
    let encoded = track.get("encoded").is_none_or(|encoded| encoded.is_null() || encoded.is_string());
    encoded.then_some((track, volume))
}

fn mix_track(track: &Value) -> Result<Value, String> {
    let encoded = js::at(track, "encoded").as_str().map(js::trim).filter(|encoded| !encoded.is_empty());
    let encoded = encoded.ok_or("Track must provide track.encoded for mix creation.")?;
    let mut track = players::decoded(encoded, &Value::Null)?;
    track["userData"] = json!({});
    track["pluginInfo"] = json!({});
    Ok(track)
}

async fn failed_mix(request: &Request, doing: &str, reason: &str) -> Response {
    log!("error", "MixAPI", "Error {doing}: {reason}");
    web::error(request, 500, reason, reason, true).await
}

async fn mixes(app: &Arc<App>, request: &Request, session: Option<&Session>, guild: &str) -> Response {
    if request.method == http::Method::GET {
        let Some(session) = session else { return no_session(request).await };
        return match session.find(guild) {
            Ok(player) => web::json(request, 200, &json!({"mixes": player.run(|state| state.mixes())})).await,
            Err(reason) => failed_mix(request, "getting mixes", &reason).await,
        };
    }
    let Some((track, volume)) = new_mix(&request.body) else { return invalid(request).await };
    if !js::truthy(js::at(app.setting("playback.mix"), "enabled")) && !app.setting("playback.mix").is_null() {
        return web::error(request, 403, "Forbidden", "Mix feature is disabled", false).await;
    }
    let Some(session) = session else { return no_session(request).await };
    let created = async {
        let track = mix_track(track)?;
        let player = session.repaired_player(app, guild);
        let mix = players::act(app, session, &player, "addMix", json!([track, volume])).await;
        match js::at(&mix, "error").as_str() {
            Some(reason) => Err(reason.to_owned()),
            None => Ok(mix),
        }
    };
    match created.await {
        Ok(mix) => {
            log!("debug", "MixAPI", "Created mix {} for guild {guild}", js::to_text(js::at(&mix, "id")));
            web::json(request, 201, &mix).await
        }
        Err(reason) => failed_mix(request, "creating mix", &reason).await,
    }
}

async fn one_mix(app: &Arc<App>, request: &Request, session: Option<&Session>, guild: &str, id: &str) -> Response {
    let volume = js::at(&request.body, "volume").as_f64().filter(|volume| (0.0..=1.0).contains(volume));
    let updates = request.method == http::Method::PATCH;
    if updates && volume.is_none() {
        return invalid(request).await;
    }
    let Some(session) = session else { return no_session(request).await };
    let player = session.repaired_player(app, guild);
    let done = match volume.filter(|_| updates) {
        Some(volume) => players::act(app, session, &player, "updateMix", json!([id, volume])).await,
        None => players::act(app, session, &player, "removeMix", json!([id])).await,
    };
    if !js::truthy(&done) {
        return web::error(request, 404, "Mix not found", "Mix not found", false).await;
    }
    match volume.filter(|_| updates) {
        Some(volume) => {
            let volume = js::number_to_string(volume);
            log!("debug", "MixAPI", "Updated mix {id} volume to {volume} for guild {guild}");
        }
        None => log!("debug", "MixAPI", "Removed mix {id} for guild {guild}"),
    }
    Response::empty(204)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_paths_are_matched_like_the_original() {
        let cases = [
            ("/v4/sessions/abc", Some(("abc", Route::Session))),
            ("/v4/sessions/abc/", Some(("abc", Route::Session))),
            ("/v4/sessions/abc/other", Some(("abc", Route::Session))),
            ("/v4/sessions/abc/players", Some(("abc", Route::Players("")))),
            ("/v4/sessions/abc/players/12/", Some(("abc", Route::Players("12")))),
            ("/v4/sessions/abc/players/12/mix", Some(("abc", Route::Mixes("12")))),
            ("/v4/sessions/abc/players/12/mix/f", Some(("abc", Route::Mix("12", "f")))),
            ("/v4/sessions/abc/players/12/lyrics/subscribe", Some(("abc", Route::Lyrics("12")))),
            ("/v4/sessions/abc/players/12/sponsorblock", Some(("abc", Route::SponsorBlock("12")))),
            ("/v4/sessions/abc/groups/g", Some(("abc", Route::Groups("g")))),
            ("/v4/sessions/abc/players/12/lyrics", None),
            ("/v4/sessions/a.b", None),
            ("/v4/sessions/", None),
        ];
        for (path, expected) in cases {
            assert_eq!(route(path), expected, "{path}");
        }
    }
}
