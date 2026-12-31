use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures, regex_replace_all};
use serde_json::{Map, Value, json};

use super::{Loaded, Source, Task, Traits, Want, empty, info_of, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::Call;
use crate::track::TrackInfo;

static PAGE: Lazy<Regex> = lazy_regex!(r"https?://(?:www\.)?genius\.com/(?:videos|a/)?([A-Za-z0-9_-]+)");
const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

pub struct Genius;

fn text(record: &Value, key: &str) -> Option<String> {
    match record.get(key)? {
        value @ (Value::String(_) | Value::Number(_)) => Some(js::to_text(value)),
        _ => None,
    }
}

fn reference(track: &Value) -> bool {
    let info = &track["info"];
    ["identifier", "title", "author", "uri", "sourceName"].iter().all(|key| info[*key].is_string())
        && ["length", "position"].iter().all(|key| info[*key].is_number())
        && ["isSeekable", "isStream"].iter().all(|key| info[*key].is_boolean())
}

fn first_reference(result: &Value) -> Option<&Value> {
    match result["loadType"].as_str() {
        Some("track") => Some(&result["data"]).filter(|track| reference(track)),
        Some("playlist") => {
            let tracks = result["data"]["tracks"].as_array()?;
            tracks.first().filter(|_| tracks.iter().all(reference))
        }
        _ => None,
    }
}

fn state_of(html: &str) -> Option<Value> {
    let (_, argument) =
        regex_captures!(r"<script[^>]*>\s*window\.__PRELOADED_STATE__\s*=\s*JSON\.parse\((.+?)\);\s*</script>"s, html)?;
    let state = js::string_literal(argument)
        .ok_or_else(|| String::from("Invalid or unexpected token"))
        .and_then(|text| serde_json::from_str::<Value>(&text).map_err(|error| error.to_string()));
    match state {
        Ok(state) => Some(state).filter(Value::is_object),
        Err(reason) => {
            log!("debug", "Genius", "JavaScript execution failed: {reason}");
            None
        }
    }
}

fn song_of<'a>(songs: &'a Value, id: &str) -> Option<&'a Value> {
    let songs = songs.as_object()?;
    let found = songs.get(id).filter(|song| song.is_object());
    found.or_else(|| {
        let numbered = songs.iter().filter(|(_, song)| song.is_object());
        numbered.min_by_key(|(key, _)| key.parse::<u64>().unwrap_or(u64::MAX)).map(|(_, song)| song)
    })
}

fn normalize(value: &str) -> String {
    let value = value.to_lowercase();
    let value = regex_replace_all!(r"feat\.?", &value, "");
    let value = regex_replace_all!(r"ft\.?", &value, "");
    let value = regex_replace_all!(r"(\s*\(.*\)\s*)", &value, "");
    let kept: String = value.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_' || js::is_space(*c)).collect();
    js::trim(&kept).to_owned()
}

fn best<'a>(candidates: &'a [Value], original: &TrackInfo) -> Option<&'a Value> {
    let (title, author) = (normalize(&original.title), normalize(&original.author));
    let score = |candidate: &Value| {
        let close = |key: &str, wanted: &str| {
            let found = normalize(candidate["info"][key].as_str().unwrap_or_default());
            u32::from(found.contains(wanted) || wanted.contains(&found)) * 100
        };
        close("title", &title) + close("author", &author)
    };
    candidates.iter().rev().max_by_key(|candidate| score(candidate))
}

fn failed(message: &str) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": "fault"}})
}

fn info(identifier: &str, title: &str, author: &str, uri: &str, artwork: &Option<String>) -> Value {
    json!({
        "identifier": identifier,
        "isSeekable": true,
        "author": author,
        "length": 0,
        "isStream": false,
        "position": 0,
        "title": title,
        "uri": uri,
        "artworkUrl": artwork,
        "isrc": null,
        "sourceName": "genius",
        "details": []
    })
}

async fn enrich(app: &App, mut basic: Value, url: &str) -> Value {
    let resolved = match app.sources.resolve(app, url).await {
        Ok(resolved) => resolved,
        Err(reason) => {
            log!("debug", "Genius", "Failed to resolve media URL {url}: {reason}; using basic info.");
            return basic;
        }
    };
    let Some(found) = first_reference(&resolved) else { return basic };
    let found = &found["info"];
    for key in ["title", "author", "length", "isStream", "isSeekable"] {
        basic[key] = found[key].clone();
    }
    if !found["artworkUrl"].is_null() {
        basic["artworkUrl"] = found["artworkUrl"].clone();
    }
    basic["isrc"] = found["isrc"].clone();
    basic
}

fn with_stream(track: &Value, stream: Value) -> Value {
    let mut result = Map::from_iter([(String::from("newTrack"), track.clone())]);
    if let Value::Object(stream) = stream {
        result.extend(stream);
    }
    Value::Object(result)
}

impl Genius {
    async fn load(&self, app: &App, url: &str) -> Loaded {
        let call = Call::get(url)
            .header("User-Agent", AGENT)
            .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8")
            .header("Accept-Language", "en-US,en;q=0.5")
            .header("Cache-Control", "no-cache")
            .header("Pragma", "no-cache")
            .plain()
            .http1();
        let reply = app.net.request(&call).await?;
        if reply.failed() {
            return Err(reply.error.unwrap_or_else(|| format!("Genius returned status {}", reply.status)));
        }
        let html = reply.body.as_str().filter(|html| !html.is_empty());
        let state = state_of(html.ok_or("Genius returned an unreadable response body")?)
            .ok_or("Could not extract Genius metadata")?;
        let page = &state["songPage"];
        let id = text(page, "song").filter(|id| !id.is_empty()).ok_or("Song ID not found in extracted data")?;
        let tracked = |key: &str, otherwise: &str| {
            let entries = page["trackingData"].as_array().into_iter().flatten().filter(|entry| entry.is_object());
            let entry = entries.into_iter().find(|entry| text(entry, "key").as_deref() == Some(key));
            entry.and_then(|entry| text(entry, "value")).unwrap_or_else(|| otherwise.to_owned())
        };
        let title = tracked("Title", "Unknown Title");
        let artist = tracked("Primary Artist", "Unknown Artist");
        let song = song_of(&state["entities"]["songs"], &id).ok_or("Song data not found in entities")?;
        let artwork = text(song, "headerImageUrl").or_else(|| text(song, "songArtImageUrl"));
        let mut tracks = Vec::new();
        for media in song["media"].as_array().into_iter().flatten() {
            let wanted = matches!(text(media, "type").as_deref(), Some("video" | "audio"));
            let Some(link) = text(media, "url").filter(|link| wanted && !link.is_empty()) else { continue };
            let provider = text(media, "provider");
            let name = format!("{title} ({})", provider.as_deref().unwrap_or("media"));
            let basic = info(&link, &name, &artist, &link, &artwork);
            let enriched = enrich(app, basic, &link).await;
            let plugin = provider
                .filter(|provider| !provider.is_empty())
                .map_or_else(|| json!({}), |provider| json!({"provider": provider}));
            tracks.push(track_of(enriched, plugin)?);
        }
        if tracks.is_empty() {
            let fallback = info(&format!("genius:{id}"), &title, &artist, url, &artwork);
            tracks.push(track_of(fallback, json!({}))?);
        }
        let name = format!("{title} - {artist} (Genius)");
        Ok(json!({
            "loadType": "playlist",
            "data": {"info": {"name": name, "selectedTrack": 0}, "pluginInfo": {}, "tracks": tracks}
        }))
    }

    async fn direct(&self, app: &App, uri: &str) -> Result<Option<Value>, String> {
        let resolved = app.sources.resolve(app, uri).await?;
        let Some(target) = first_reference(&resolved) else { return Ok(None) };
        let stream = app.sources.track_url(app, &info_of(&target["info"]), Want::default(), false).await?;
        Ok(Some(with_stream(target, stream)))
    }

    async fn stream(&self, app: &App, track: &TrackInfo) -> Loaded {
        let uri = track.uri.as_deref().unwrap_or_default();
        if uri.starts_with("http") {
            match self.direct(app, uri).await {
                Ok(Some(result)) => return Ok(result),
                Ok(None) => {}
                Err(reason) => log!("debug", "Genius", "Direct resolve failed for {uri}: {reason}"),
            }
        }
        let query = format!("{} {}", track.title, track.author);
        let found = app.sources.search_with_default(app, &query).await;
        let listed =
            found["data"].as_array().filter(|list| found["loadType"] == "search" && list.iter().all(reference));
        let candidates = listed.map(Vec::as_slice).unwrap_or_default();
        if candidates.is_empty() {
            return Ok(failed("No alternative stream found via default search."));
        }
        let Some(chosen) = best(candidates, track) else {
            return Ok(failed("No suitable alternative stream found after filtering."));
        };
        let stream = app.sources.track_url(app, &info_of(&chosen["info"]), Want::default(), false).await?;
        Ok(with_stream(chosen, stream))
    }
}

impl Source for Genius {
    fn traits(&self) -> Traits {
        Traits { patterns: vec![Regex::clone(&PAGE)], priority: 100, ..Traits::default() }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async {
            log!("info", "Sources", "Loaded Genius source (Video/Audio/Article).");
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, _app: &'a App, _query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async { Ok(empty()) }.boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            if !PAGE.is_match(url) {
                return Ok(empty());
            }
            self.load(app, url).await.or_else(|reason| {
                log!("error", "Genius", "Error resolving URL: {reason}");
                Ok(failed(&reason))
            })
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move { self.stream(app, track).await.or_else(|reason| Ok(failed(&reason))) }.boxed()
    }
}
