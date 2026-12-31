use std::sync::Arc;

use lazy_regex::regex_is_match;
use serde_json::{Map, Value, json};

use crate::app::App;
use crate::js;
use crate::log;
use crate::player::{Player, voice_update};
use crate::sessions::Session;
use crate::track::{self, DecodedInfo, number};
use crate::web::{self, Request, Response};

const FADES: [&str; 6] = ["trackStart", "trackEnd", "trackStop", "seek", "pause", "resume"];
const LOUDEST: f64 = 1000.0;
const LONGEST_CROSSFADE_MS: f64 = 30_000.0;

pub fn is_guild(id: &str) -> bool {
    regex_is_match!(r"^[0-9]{17,20}$", id)
}

fn field<'a>(body: &'a Value, name: &str) -> Option<&'a Value> {
    body.get(name)
}

fn absent_or(body: &Value, name: &str, check: impl Fn(&Value) -> bool) -> bool {
    field(body, name).is_none_or(check)
}

fn is_text_or_null(value: &Value) -> bool {
    value.is_string() || value.is_null()
}

fn is_time(value: &Value) -> bool {
    value.as_f64().is_some_and(|time| time >= 0.0)
}

fn is_track(value: &Value) -> bool {
    value.is_null()
        || (value.is_object()
            && absent_or(value, "encoded", is_text_or_null)
            && absent_or(value, "identifier", Value::is_string)
            && absent_or(value, "audioTrackId", is_text_or_null)
            && absent_or(value, "language", is_text_or_null))
}

fn wanted_position(body: &Value) -> Option<&Value> {
    field(body, "position").filter(|position| !position.is_null()).or_else(|| field(body, "startTime"))
}

pub fn has_valid_changes(body: &Value) -> bool {
    body.is_object()
        && absent_or(body, "endTime", |end| end.is_null() || is_time(end))
        && absent_or(body, "volume", |volume| volume.as_f64().is_some_and(|volume| (0.0..=LOUDEST).contains(&volume)))
        && ["paused", "loudnessNormalizer", "ducking"].iter().all(|name| absent_or(body, name, Value::is_boolean))
        && ["filters", "fading"].iter().all(|name| absent_or(body, name, Value::is_object))
}

fn is_player_patch(body: &Value) -> bool {
    has_valid_changes(body)
        && absent_or(body, "track", is_track)
        && absent_or(body, "nextTrack", is_track)
        && absent_or(body, "encodedTrack", is_text_or_null)
        && wanted_position(body).is_none_or(is_time)
        && absent_or(body, "crossfade", Value::is_object)
        && absent_or(body, "voice", |voice| voice_update(voice).is_some())
}

pub enum Choice {
    Keep,
    Stop,
    Play(Value),
}

impl Choice {
    pub fn read(track: &Value) -> Result<Self, String> {
        let encoded = match field(track, "encoded") {
            None if js::truthy(js::at(track, "identifier")) => {
                return Err(String::from("Track identifier loading is not supported."));
            }
            None => return Ok(Self::Keep),
            Some(encoded) => encoded.as_str(),
        };
        encoded.map_or(Ok(Self::Stop), |encoded| decoded(encoded, track).map(Self::Play))
    }

    pub fn play(&self, body: &Value, no_replace: Option<bool>) -> Option<Value> {
        let Self::Play(track) = self else { return None };
        let mut playing = json!({
            "encoded": track["encoded"],
            "info": track["info"]
        });
        let mut keep = |name: &str, value: Option<Value>| {
            if let Some(value) = value {
                playing[name] = value;
            }
        };
        keep("userData", js::at(body, "track").get("userData").cloned());
        keep("noReplace", no_replace.map(Value::Bool));
        keep("startTime", wanted_position(body).filter(|start| start.is_number()).cloned());
        keep("endTime", field(body, "endTime").filter(|end| !end.is_null()).cloned());
        keep("audioTrackId", track.get("audioTrackId").cloned());
        Some(playing)
    }
}

pub fn decoded(encoded: &str, asked: &Value) -> Result<Value, String> {
    let decoded = track::decode(&encoded.replace(' ', "+"))?;
    let mut info = serde_json::to_value(DecodedInfo(&decoded.info)).map_err(|reason| reason.to_string())?;
    if info["uri"].is_null() {
        info["uri"] = "".into();
    }
    let mut track = json!({"encoded": decoded.encoded, "info": info});
    let language = ["language", "audioTrackId"].iter().find_map(|name| js::at(asked, name).as_str());
    if let Some(language) = language {
        track["audioTrackId"] = language.into();
    }
    Ok(track)
}

fn sanitized_fading(raw: &Value) -> Value {
    let mut safe = Map::from_iter([(String::from("enabled"), (js::at(raw, "enabled") == true).into())]);
    for name in FADES {
        let section = js::at(raw, name);
        let kind = js::at(section, "type").as_str();
        let kind = kind.filter(|kind| matches!(*kind, "volume" | "tape" | "scratch" | "both")).unwrap_or("volume");
        let fade = json!({
            "duration": number(js::at(section, "duration").as_f64().unwrap_or_default().max(0.0)),
            "curve": js::at(section, "curve").as_str().unwrap_or("linear"),
            "type": kind
        });
        safe.insert(name.to_owned(), fade);
    }
    let ducking = js::at(raw, "ducking");
    if ducking.is_object() {
        let safe_ducking = json!({
            "enabled": js::at(ducking, "enabled") == true,
            "duration": number(js::at(ducking, "duration").as_f64().map_or(500.0, |duration| duration.max(0.0))),
            "targetVolume": number(js::at(ducking, "targetVolume").as_f64().map_or(0.3, |volume| volume.clamp(0.0, 1.0))),
            "curve": js::at(ducking, "curve").as_str().unwrap_or("linear")
        });
        safe.insert(String::from("ducking"), safe_ducking);
    }
    Value::Object(safe)
}

fn sanitized_crossfade(raw: &Value) -> Value {
    let time = |name: &str, least: f64, usual: f64| {
        let value = field(raw, name).map_or(f64::NAN, js::to_number);
        number(if value.is_finite() { js::round(value).clamp(least, LONGEST_CROSSFADE_MS) } else { usual })
    };
    let curve = js::at(raw, "curve").as_str().filter(|curve| matches!(*curve, "linear" | "sine" | "sinusoidal"));
    json!({
        "enabled": js::at(raw, "enabled") == true,
        "duration": time("duration", 0.0, 5000.0),
        "curve": curve.unwrap_or("sinusoidal"),
        "mode": if js::at(raw, "mode") == "stream" { "stream" } else { "preload" },
        "minBufferMs": time("minBufferMs", 20.0, 250.0),
        "bufferMs": time("bufferMs", 0.0, 0.0)
    })
}

pub async fn act(app: &App, session: &Session, player: &Arc<Player>, command: &str, args: Value) -> Value {
    match app.plugins.intercepted(app, &session.id, &player.guild, command, args).await {
        Ok(args) => player.command(command, &args).await.unwrap_or_default(),
        Err(result) => result,
    }
}

pub async fn change(app: &App, session: &Session, player: &Arc<Player>, body: &Value, seeks: bool, ends: bool) {
    let act = |command, args| act(app, session, player, command, args);
    if let Some(volume) = field(body, "volume").filter(|volume| volume.is_number()) {
        act("volume", json!([volume])).await;
    }
    if let Some(paused) = field(body, "paused").filter(|paused| paused.is_boolean()) {
        act("pause", json!([paused])).await;
    }
    if let Some(position) = wanted_position(body).filter(|position| seeks && position.is_number()) {
        act("seek", json!([position])).await;
    }
    if let Some(end) = field(body, "endTime").filter(|_| ends) {
        let position = player.run(|state| state.position());
        act("seek", json!([number(position), end])).await;
    }
    if let Some(filters) = field(body, "filters") {
        act("setFilters", json!([filters])).await;
    }
    if let Some(fading) = field(body, "fading") {
        act("setFading", json!([sanitized_fading(fading)])).await;
    }
}

pub async fn tune(app: &App, session: &Session, player: &Arc<Player>, body: &Value) {
    for (name, command) in [("loudnessNormalizer", "setLoudnessNormalizer"), ("ducking", "setDucking")] {
        if let Some(enabled) = field(body, name).filter(|enabled| enabled.is_boolean()) {
            act(app, session, player, command, json!([enabled])).await;
        }
    }
}

async fn patch(
    app: &Arc<App>,
    session: &Session,
    guild: &str,
    body: &Value,
    no_replace: Option<bool>,
) -> Result<Value, String> {
    let player = session.permitted_player(app, guild).await?;
    let act = |command, args| act(app, session, &player, command, args);
    if let Some(voice) = field(body, "voice") {
        act("updateVoice", json!([voice])).await;
    }
    if js::truthy(js::at(body, "encodedTrack")) {
        return Err(String::from("The `encodedTrack` field is deprecated. Use `track.encoded` instead."));
    }
    let choice = Choice::read(js::at(body, "track"))?;
    if matches!(choice, Choice::Stop) {
        act("stop", json!([])).await;
    }
    let play = choice.play(body, no_replace);
    let plays = play.is_some();
    if let Some(play) = play {
        act("play", json!([play])).await;
    }
    match field(body, "nextTrack") {
        Some(next) if next.is_null() || field(next, "encoded").is_some_and(Value::is_null) => {
            act("clearNextTrack", json!([])).await;
        }
        Some(next) => {
            if let Some(encoded) = js::at(next, "encoded").as_str() {
                let mut track = decoded(encoded, next)?;
                if let Some(data) = field(next, "userData") {
                    track["userData"] = data.clone();
                }
                act("preload", json!([track])).await;
            }
        }
        None => {}
    }
    change(app, session, &player, body, !plays, true).await;
    if let Some(crossfade) = field(body, "crossfade") {
        act("setCrossfade", json!([sanitized_crossfade(crossfade)])).await;
    }
    tune(app, session, &player, body).await;
    Ok(act("toJSON", json!([])).await)
}

pub async fn handle(app: &Arc<App>, request: &Request, session: &Session, guild: &str) -> Response {
    let method = request.method.as_str();
    if guild.is_empty() {
        if method != "GET" {
            return web::error(request, 405, "Method Not Allowed", "Method Not Allowed", false).await;
        }
        let players: Vec<Value> = session.players().iter().map(|player| player.run(|state| state.json())).collect();
        return web::json(request, 200, &players).await;
    }
    let result = match method {
        "GET" => match session.find(guild) {
            Ok(player) => Ok(act(app, session, &player, "toJSON", json!([])).await),
            Err(reason) => Err(reason),
        },
        "DELETE" => {
            let payload = json!({"sessionId": session.id, "guildId": guild});
            if session.player(guild).is_none() || app.plugins.commanded(app, "destroyPlayer", payload).await.is_some() {
                session.close_player(app, guild);
            }
            return Response::empty(204);
        }
        _ => {
            let body = &request.body;
            if !is_player_patch(body) {
                log!("warn", "PlayerUpdate", "Invalid payload for guild {guild}: Invalid payload");
                return web::error(request, 400, "Bad Request", "Invalid payload", false).await;
            }
            let no_replace = request.query("noReplace").map(|value| value.to_lowercase());
            if no_replace.as_deref().is_some_and(|value| !matches!(value, "true" | "false")) {
                return web::error(request, 400, "Bad Request", "Invalid query parameters", false).await;
            }
            patch(app, session, guild, body, no_replace.map(|value| value == "true")).await
        }
    };
    match result {
        Ok(player) => web::json(request, 200, &player).await,
        Err(reason) if reason.to_lowercase().contains("player not found") => {
            web::error(request, 404, "Not Found", &reason, false).await
        }
        Err(reason) => {
            log!("error", "PlayerUpdate", "Unhandled error: {reason}");
            web::error(request, 500, "Internal Server Error", &reason, true).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn player_patches_are_checked_like_the_original() {
        let good = [
            json!({}),
            json!({"track": null, "nextTrack": null}),
            json!({"track": {"encoded": null}}),
            json!({"position": null}),
            json!({"position": null, "startTime": 5}),
            json!({"endTime": null, "volume": 1000}),
            json!({"voice": {"token": "a", "endpoint": "b", "sessionId": "c", "channelId": null}}),
        ];
        let bad = [
            json!(null),
            json!([]),
            json!({"track": "a"}),
            json!({"track": {"identifier": null}}),
            json!({"startTime": null}),
            json!({"position": -1}),
            json!({"volume": 1001}),
            json!({"volume": null}),
            json!({"paused": "true"}),
            json!({"filters": []}),
            json!({"voice": null}),
            json!({"voice": {"token": "a", "endpoint": "", "sessionId": "c"}}),
        ];
        assert!(good.iter().all(is_player_patch));
        for body in bad {
            assert!(!is_player_patch(&body), "{body}");
        }
    }

    #[test]
    fn fades_are_cleaned_up() {
        let safe = sanitized_fading(&json!({
            "enabled": true,
            "seek": {"duration": -5, "curve": "sine", "type": "nope"},
            "pause": {"duration": 250, "type": "tape"},
            "ducking": {"targetVolume": 7}
        }));
        assert_eq!(safe["seek"], json!({"duration": 0, "curve": "sine", "type": "volume"}));
        assert_eq!(safe["pause"], json!({"duration": 250, "curve": "linear", "type": "tape"}));
        assert_eq!(safe["ducking"], json!({"enabled": false, "duration": 500, "targetVolume": 1, "curve": "linear"}));
        let crossfade = sanitized_crossfade(&json!({"duration": "12.6", "minBufferMs": 1, "curve": "x"}));
        let expected = json!({
            "enabled": false, "duration": 13, "curve": "sinusoidal", "mode": "preload", "minBufferMs": 20, "bufferMs": 0
        });
        assert_eq!(crossfade, expected);
    }
}
