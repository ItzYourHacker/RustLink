use serde::Serialize;
use serde::ser::{SerializeMap, Serializer};
use serde_json::{Value, json};

use crate::js;
use crate::log;
use crate::track::{self, DecodedInfo, DecodedTrack, TrackInfo};
use crate::web::{self, Request, Response};

struct SingleTrack<'a>(&'a DecodedTrack);

impl Serialize for SingleTrack<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let track = self.0;
        let plugin_info = if track.details.is_empty() { json!({}) } else { json!({"details": track.details}) };
        let mut map = serializer.serialize_map(Some(5))?;
        map.serialize_entry("encoded", &track.encoded)?;
        map.serialize_entry("info", &DecodedInfo(&track.info))?;
        map.serialize_entry("pluginInfo", &plugin_info)?;
        map.serialize_entry("userData", &json!({}))?;
        map.serialize_entry("messageFlags", &track.message_flags)?;
        map.end()
    }
}

pub fn encoded_track_parameter(request: &Request) -> Option<String> {
    let value = request.query("encodedTrack")?;
    let value = js::trim(&value);
    (!value.is_empty()).then(|| value.replace(' ', "+"))
}

pub async fn decode_one(request: &Request) -> Response {
    let Some(encoded) = encoded_track_parameter(request) else {
        return web::error(request, 400, "Bad Request", "Missing encodedTrack parameter.", true).await;
    };
    log!("debug", "Tracks", "Decoding track: {encoded}");
    match track::decode(&encoded) {
        Ok(decoded) => web::json(request, 200, &SingleTrack(&decoded)).await,
        Err(reason) => {
            log!("error", "Tracks", "Failed to decode track {encoded}: Error: {reason}");
            web::error(request, 500, "Failed to decode track", &reason, true).await
        }
    }
}

pub async fn decode_many(request: &Request) -> Response {
    let list: Option<Vec<String>> = request.body.as_array().filter(|items| !items.is_empty()).and_then(|items| {
        items
            .iter()
            .map(|item| item.as_str().filter(|text| !js::trim(text).is_empty()).map(|text| text.replace(' ', "+")))
            .collect()
    });
    let Some(list) = list else {
        let message = "encodedTracks parameter must be a non-empty array of strings.";
        return web::error(request, 400, "Invalid request", message, true).await;
    };
    log!("debug", "Tracks", "Decoding {} tracks.", list.len());
    let decoded: Result<Vec<DecodedTrack>, String> = list.iter().map(|encoded| track::decode(encoded)).collect();
    match decoded {
        Ok(tracks) => web::json(request, 200, &tracks).await,
        Err(reason) => {
            log!(
                "error",
                "Tracks",
                "Failed to decode one or more tracks from a batch of {}. Error: {reason}",
                list.len()
            );
            web::error(request, 500, "Failed to decode track", &reason, true).await
        }
    }
}

fn nullable_text(value: Option<&Value>) -> Option<Option<String>> {
    match value? {
        Value::Null => Some(None),
        Value::String(text) => Some(Some(text.clone())),
        _ => None,
    }
}

fn encode_input(candidate: &Value) -> Option<(TrackInfo, Vec<Option<String>>)> {
    let text = |name: &str| candidate.get(name)?.as_str().map(str::to_owned);
    let details = candidate.get("details")?.as_array()?;
    let info = TrackInfo {
        title: text("title")?,
        author: text("author")?,
        length: candidate.get("length")?.as_f64()?,
        identifier: text("identifier")?,
        is_seekable: true,
        is_stream: candidate.get("isStream")?.as_bool()?,
        uri: nullable_text(candidate.get("uri"))?,
        artwork_url: nullable_text(candidate.get("artworkUrl"))?,
        isrc: nullable_text(candidate.get("isrc"))?,
        source_name: text("sourceName")?,
        position: candidate.get("position")?.as_f64()?,
        audio_track: None,
    };
    let details = details.iter().map(|detail| nullable_text(Some(detail))).collect::<Option<_>>()?;
    Some((info, details))
}

fn unwrap_info(value: &Value) -> &Value {
    value.get("info").filter(|info| info.is_object()).unwrap_or(value)
}

pub async fn encode_one(request: &Request) -> Response {
    let invalid = "Track payload must be a valid track info object.";
    let parameter = request.query("track").map(|text| js::trim(&text).to_owned()).filter(|text| !text.is_empty());
    let candidate = match parameter {
        Some(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Null) => {
                return web::error(request, 400, "Bad Request", "Track payload is required.", true).await;
            }
            Ok(value) => value,
            Err(_) => return web::error(request, 400, "Bad Request", invalid, true).await,
        },
        None if request.body.is_object() => unwrap_info(&request.body).clone(),
        None => return web::error(request, 400, "Bad Request", "Track payload is required.", true).await,
    };
    let Some((info, details)) = encode_input(&candidate) else {
        return web::error(request, 400, "Bad Request", invalid, true).await;
    };
    log!("debug", "Tracks", "Encoding track: {}", info.identifier);
    match track::encode(&info, &details) {
        Ok(encoded) => web::json(request, 200, &encoded).await,
        Err(reason) => {
            log!("error", "Tracks", "Failed to encode track {}: Error: {reason}", info.identifier);
            web::error(request, 500, "Failed to encode track", &reason, true).await
        }
    }
}

pub async fn encode_many(request: &Request) -> Response {
    let tracks: Option<Vec<_>> = request
        .body
        .as_array()
        .filter(|items| !items.is_empty())
        .and_then(|items| items.iter().map(|item| encode_input(unwrap_info(item))).collect());
    let Some(tracks) = tracks else {
        let message = "tracks parameter must be an array and cannot be empty.";
        return web::error(request, 400, "Invalid request", message, true).await;
    };
    log!("debug", "Tracks", "Encoding {} tracks.", tracks.len());
    let encoded: Result<Vec<String>, String> =
        tracks.iter().map(|(info, details)| track::encode(info, details)).collect();
    match encoded {
        Ok(encoded) => web::json(request, 200, &encoded).await,
        Err(reason) => {
            log!(
                "error",
                "Tracks",
                "Failed to encode one or more tracks from a batch of {}. Error: {reason}",
                tracks.len()
            );
            web::error(request, 500, "Failed to encode track", &reason, true).await
        }
    }
}
