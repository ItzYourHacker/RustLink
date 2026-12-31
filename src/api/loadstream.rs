use bytes::Bytes;
use serde_json::{Value, json};
use tokio::sync::mpsc::Receiver;
use tokio_util::sync::DropGuard;

use crate::app::App;
use crate::audio::decode::{Quality, Window};
use crate::audio::resource::{Raw, raw_pcm};
use crate::js;
use crate::log;
use crate::plugins::sound::Sound;
use crate::sources::{Want, info_of};
use crate::streams::{self, StreamRequest};
use crate::track::{self, TrackInfo};
use crate::web::{self, Request, Response};

const KIND: &str = "audio/l16;rate=48000;channels=2";
const LOUDEST: f64 = 1000.0;
const NOT_RANGED: [&str; 3] = ["hls", "sabr", "dash"];

#[derive(Debug, PartialEq)]
struct Input {
    encoded: String,
    volume: f64,
    position: f64,
    filters: Value,
}

fn checked(encoded: &str, volume: Option<f64>, position: Option<f64>, filters: Value) -> Option<Input> {
    let volume = volume.unwrap_or(100.0);
    let position = position.unwrap_or_default();
    let valid = (0.0..=LOUDEST).contains(&volume) && position.is_finite() && position >= 0.0;
    valid.then(|| Input { encoded: encoded.replace(' ', "+"), volume, position, filters })
}

fn from_body(body: &Value) -> Option<Input> {
    let encoded = js::at(body, "encodedTrack").as_str().filter(|encoded| !js::trim(encoded).is_empty())?;
    let number = |name: &str| body.get(name).map_or(Some(None), |value| value.as_f64().map(Some));
    let filters = body.get("filters").cloned().unwrap_or_else(|| json!({}));
    checked(encoded, number("volume")?, number("position")?, filters).filter(|input| input.filters.is_object())
}

fn from_query(request: &Request) -> Option<Input> {
    let encoded = request.query("encodedTrack")?;
    let encoded = js::trim(&encoded);
    if encoded.is_empty() {
        return None;
    }
    let number = |text: Option<String>| text.filter(|text| !text.is_empty()).map(|text| js::parse_number(&text));
    let filters = request.query("filters").and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let filters = filters.filter(Value::is_object).unwrap_or_else(|| json!({}));
    let position = request.query("position").or_else(|| request.query("t"));
    checked(encoded, number(request.query("volume")), number(position), filters)
}

async fn open(
    app: &App,
    track: &TrackInfo,
    input: &Input,
) -> Result<(Receiver<Result<Bytes, String>>, DropGuard), String> {
    let found = app.sources.track_url(app, track, Want::default(), false).await?;
    if js::truthy(js::at(&found, "exception")) {
        let message = js::at(&found, "exception.message").as_str().filter(|message| !message.is_empty());
        return Err(message.unwrap_or("Failed to get track URL").to_owned());
    }
    let mirrored = js::at(&found, "newTrack.info");
    let info = if mirrored.is_object() { info_of(mirrored) } else { track.clone() };
    let text = |name: &str| js::at(&found, name).as_str().filter(|text| !text.is_empty());
    let protocol = text("protocol").unwrap_or_default();
    let ranged = (input.position > 0.0 || !app.has_source_worker())
        && text("url").is_some()
        && info.source_name != "local"
        && (input.position > 0.0 || info.source_name != "deezer")
        && !NOT_RANGED.contains(&protocol);
    let known = text("format").map(str::to_owned);
    let (feed, kind, window) = if ranged {
        let kind = known.or_else(|| text("url").map(streams::extension));
        let feed = app.sources.ranged(app, &info.source_name, &found).await?;
        (feed, kind, Window { start: input.position / 1000.0, ..Window::default() })
    } else {
        let request = StreamRequest {
            track: &info,
            url: text("url").unwrap_or_default(),
            protocol,
            data: js::at(&found, "additionalData"),
            start: input.position,
        };
        let stream = app.sources.load_stream(app, request).await?;
        let dropped = if info.is_stream { 0.0 } else { input.position / 1000.0 };
        let kind = stream.kind.filter(|kind| !kind.is_empty()).or(known);
        (stream.feed, kind, Window { dropped, ..Window::default() })
    };
    let quality = app.setting("playback.audio.resamplingQuality").as_str().unwrap_or("fastest");
    raw_pcm(Raw {
        sound: app.handle().upgrade().as_ref().and_then(Sound::open),
        normalize: true,
        feed,
        kind: kind.unwrap_or_else(|| String::from("unknown")),
        quality: Quality::named(quality),
        window,
        volume: input.volume / 100.0,
        filters: input.filters.clone(),
    })
}

async fn refused(app: &App, request: &Request, reason: &str) -> Response {
    if !app.has_source_worker() {
        log!("error", "LoadStream", "Fatal handler error: Error: {reason}");
        return web::error(request, 500, "Internal Server Error", reason, false).await;
    }
    web::error_at(request, 500, "Worker Error", reason, &request.target, false).await
}

pub async fn handle(app: &App, request: &Request) -> Response {
    if !app.enabled("api.enableLoadStreamEndpoint") {
        return web::error(request, 404, "Not Found", "The requested route was not found.", false).await;
    }
    let input = if request.method == http::Method::POST { from_body(&request.body) } else { from_query(request) };
    let Some(input) = input else {
        return web::error(request, 400, "Bad Request", "Invalid parameters", false).await;
    };
    let track = match track::decode(&input.encoded) {
        Ok(track) => track.info,
        Err(reason) => return web::error(request, 500, "Internal Server Error", &reason, false).await,
    };
    let (mut chunks, input) = match open(app, &track, &input).await {
        Ok(chunks) => chunks,
        Err(reason) => return refused(app, request, &reason).await,
    };
    let first = match chunks.recv().await {
        Some(Ok(first)) => first,
        Some(Err(reason)) => return refused(app, request, &reason).await,
        None => Bytes::new(),
    };
    let mut response = Response::typed(200, KIND, Bytes::new());
    response.body = web::flowing(first, chunks, input);
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameters_come_from_the_query_or_the_body() -> Result<(), String> {
        let query = Request::synthetic("GET", "/v4/loadstream?encodedTrack=a%20b&volume=50&t=2000&filters=[]", &[])?;
        let expected = Input { encoded: String::from("a+b"), volume: 50.0, position: 2000.0, filters: json!({}) };
        assert_eq!(from_query(&query), Some(expected));
        let loud = Request::synthetic("GET", "/v4/loadstream?encodedTrack=a&volume=1001", &[])?;
        assert_eq!(from_query(&loud), None);
        assert_eq!(from_body(&json!({"encodedTrack": "a"})).map(|input| input.volume), Some(100.0));
        for bad in [
            json!({"encodedTrack": " "}),
            json!({"encodedTrack": "a", "volume": "1"}),
            json!({"encodedTrack": "a", "filters": []}),
        ] {
            assert_eq!(from_body(&bad), None);
        }
        Ok(())
    }
}
