use std::time::Duration;

use lazy_regex::{regex_captures, regex_is_match};
use serde_json::{Value, json};

use super::codec::encoded_track_parameter;
use crate::app::App;
use crate::js;
use crate::log;
use crate::meanings;
use crate::sources::{Loaded, Want, at_player};
use crate::track;
use crate::web::{self, Request, Response};

const MISSING: &str = "identifier parameter is required.";

enum Target {
    Url(String),
    Unified(String),
    Search { source: String, query: String },
}

fn parse(identifier: &str, default: &Value) -> Target {
    let default = || js::to_text(if default.is_array() { js::at(default, "0") } else { default });
    let search = |source: String, query: &str| Target::Search { source, query: query.to_owned() };
    if regex_is_match!("^(?:https?|ftts)://"i, identifier) {
        return Target::Url(identifier.to_owned());
    }
    let is_drive = regex_is_match!(r"^[A-Z]:\\"i, identifier);
    let named = regex_captures!("^([A-Za-z0-9]+):([^\n\r\u{2028}\u{2029}]+)$", identifier);
    if let Some((_, source, query)) = named.filter(|(_, _, query)| !is_drive && !query.starts_with("//")) {
        return match source {
            "search" => Target::Unified(query.to_owned()),
            _ if source.eq_ignore_ascii_case("isrc") => search(default(), query),
            _ => search(source.to_owned(), query),
        };
    }
    if regex_is_match!("^(?:/|[A-Z]:\\\\|\\\\)[^\n\r\u{2028}\u{2029}]+$"i, identifier) {
        return search(String::from("local"), identifier);
    }
    search(default(), identifier)
}

async fn answer(app: &App, request: &Request, result: Loaded, failure: &str) -> Response {
    if app.has_source_worker() {
        return match result {
            Ok(result) => Response::typed(200, "application/json", js::stringify(&result)),
            Err(reason) => web::error_at(request, 500, "Worker Error", &reason, &request.target, false).await,
        };
    }
    match result {
        Ok(result) => web::json(request, 200, &result).await,
        Err(reason) => web::error(request, 500, failure, &reason, true).await,
    }
}

pub async fn tracks(app: &App, request: &Request) -> Response {
    let identifier = request.query("identifier").unwrap_or_default();
    let identifier = js::trim(&identifier);
    if identifier.is_empty() {
        log!("warn", "Tracks", "{MISSING}");
        return web::error(request, 400, "missing identifier parameter", MISSING, true).await;
    }
    log!("debug", "Tracks", "Loading tracks with identifier: \"{identifier}\"");
    let target = parse(identifier, app.setting("search.defaultSource"));
    let sources = &app.sources;
    let result = match &target {
        Target::Url(url) => sources.resolve(app, url).await,
        Target::Unified(query) => sources.unified_search(app, query).await,
        Target::Search { source, query } => sources.search(app, source, query).await,
    };
    if let Err(reason) = result.as_ref().map_err(String::as_str)
        && !app.has_source_worker()
    {
        log!("error", "Tracks", "Failed to load track with identifier \"{identifier}\": Error: {reason}");
    }
    answer(app, request, result, "failed to load track").await
}

pub async fn lyrics(app: &App, request: &Request) -> Response {
    const MISSING: &str = "Missing encodedTrack parameter.";
    let Some(encoded) = encoded_track_parameter(request) else {
        log!("warn", "Lyrics", "{MISSING}");
        return web::error(request, 400, "Bad Request", MISSING, false).await;
    };
    let language =
        request.query("lang").map(|language| js::trim(&language).to_owned()).filter(|language| !language.is_empty());
    let track = match track::decode(&encoded) {
        Ok(track) => track.info,
        Err(reason) => {
            log!("error", "Lyrics", "Failed to load lyrics: Error: {reason}");
            return web::error(request, 500, "Internal Server Error", &reason, true).await;
        }
    };
    let shown = language.as_ref().map(|language| format!(" (Lang: {language})")).unwrap_or_default();
    log!("debug", "Lyrics", "Request to load lyrics for: {}{shown}", track.title);
    let result = app.lyrics.load(app, &track, language.as_deref(), false).await;
    if let Err(reason) = &result {
        log!("error", "Lyrics", "Failed to load lyrics: Error: {reason}");
    }
    answer(app, request, result, "Internal Server Error").await
}

pub async fn stream(app: &App, request: &Request) -> Response {
    if !app.enabled("api.enableTrackStreamEndpoint") {
        return web::error(request, 404, "Not Found", "The requested route was not found.", false).await;
    }
    let Some(encoded) = encoded_track_parameter(request) else {
        return web::error(request, 400, "Bad Request", "Missing encodedTrack parameter.", false).await;
    };
    let itag = request.query("itag").filter(|itag| !itag.is_empty()).map(|itag| js::parse_number(&itag));
    if itag.is_some_and(|itag| !itag.is_finite()) {
        return web::error(request, 400, "Bad Request", "itag parameter must be a valid number.", true).await;
    }
    let refresh = matches!(request.query("refresh").as_deref(), Some("true" | "1"));
    let checked = std::env::var("RUSTLINK_CHECK_STREAM_URLS").is_ok_and(|value| value == "true");
    let want = Want { itag, refresh, unchecked: !refresh && !checked };
    let result = match track::decode(&encoded) {
        Ok(track) => resolve_stream(app, &track.info, want).await,
        Err(reason) => Err(reason),
    };
    match result {
        Ok(result) => match js::at(&result, "exception.message").as_str() {
            Some(message) => web::error(request, 500, "Internal Server Error", message, false).await,
            None => web::json(request, 200, &result).await,
        },
        Err(reason) => {
            log!("error", "TrackStream", "Failed to get track stream for {encoded}: Error: {reason}");
            web::error(request, 500, "Internal Server Error", &reason, true).await
        }
    }
}

pub async fn chapters(app: &App, request: &Request) -> Response {
    let Some(encoded) = encoded_track_parameter(request) else {
        return web::error(request, 400, "Bad Request", "Missing encodedTrack parameter.", false).await;
    };
    let track = match track::decode(&encoded) {
        Ok(track) => track.info,
        Err(reason) => {
            log!("error", "Chapters", "Failed to load chapters: Error: {reason}");
            return web::error(request, 500, "Internal Server Error", &reason, true).await;
        }
    };
    if !matches!(track.source_name.as_str(), "youtube" | "ytmusic") {
        return web::json(request, 200, &json!([])).await;
    }
    log!("debug", "Chapters", "Request to load chapters for: {}", track.title);
    let chapters = app.sources.chapters(app, &track).await;
    answer(app, request, Ok(chapters.into()), "Internal Server Error").await
}

pub async fn meaning(app: &App, request: &Request) -> Response {
    const MISSING: &str = "encodedTrack parameter is required.";
    let Some(encoded) = encoded_track_parameter(request) else {
        log!("warn", "Meaning", "{MISSING}");
        return web::error(request, 400, "missing encodedTrack parameter", MISSING, true).await;
    };
    let track = match track::decode(&encoded) {
        Ok(track) => track.info,
        Err(reason) => {
            log!("warn", "Meaning", "Invalid encoded track: {reason}");
            return web::error(request, 400, "invalid encodedTrack", &reason, true).await;
        }
    };
    let language =
        request.query("lang").map(|language| js::trim(&language).to_owned()).filter(|language| !language.is_empty());
    let result = meanings::load(app, &track, language.as_deref().unwrap_or("en")).await;
    if !app.has_source_worker() && js::at(&result, "loadType") == "error" {
        let message = js::to_text(js::at(&result, "data.message"));
        return web::error(request, 500, "failed to load meaning", &message, true).await;
    }
    answer(app, request, Ok(result), "failed to load meaning").await
}

async fn resolve_stream(app: &App, info: &track::TrackInfo, want: Want) -> Loaded {
    let lookup = at_player(app.sources.track_url(app, info, want, false));
    if !app.cluster_enabled {
        return lookup.await;
    }
    let attempt = app.setting("cluster.commandTimeout").as_f64().filter(|ms| *ms > 0.0).unwrap_or(6000.0);
    let attempts = app.setting("cluster.maxRetries").as_f64().filter(|n| *n > 0.0).unwrap_or(2.0) + 1.0;
    let limit = attempt * attempts + 500.0 * (attempts - 1.0);
    match tokio::time::timeout(Duration::from_millis(limit as u64), lookup).await {
        Ok(result) => result,
        Err(_) => Err(format!("Worker command timeout after {} attempts", js::number_to_string(attempts))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(identifier: &str) -> String {
        match parse(identifier, &json!(["youtube", "soundcloud"])) {
            Target::Url(url) => format!("url {url}"),
            Target::Unified(query) => format!("unified {query}"),
            Target::Search { source, query } => format!("{source} {query}"),
        }
    }

    #[test]
    fn identifiers_split_like_the_original() {
        assert_eq!(shown("ytsearch:a:b"), "ytsearch a:b");
        assert_eq!(shown("search:x"), "unified x");
        assert_eq!(shown("ISRC:GB1"), "youtube GB1");
        assert_eq!(shown("HTTPS://x.test"), "url HTTPS://x.test");
        assert_eq!(shown("ftts://hi"), "url ftts://hi");
        assert_eq!(shown("ftp://x"), "youtube ftp://x");
        assert_eq!(shown("/music/a.mp3"), "local /music/a.mp3");
        assert_eq!(shown("C:\\music\\a.mp3"), "local C:\\music\\a.mp3");
        assert_eq!(shown("plain words"), "youtube plain words");
    }
}
