use futures_util::FutureExt;
use indexmap::IndexSet;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures, regex_captures_iter, regex_replace};
use serde_json::{Map, Value, json};
use url::Url;

use super::{Audio, Loaded, Source, Task, Traits, Want, decode_component, empty, exception, info_of, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::matching;
use crate::net::Call;
use crate::streams::StreamRequest;
use crate::track::TrackInfo;

static PAGE: Lazy<Regex> = lazy_regex!(r"^https?://(?:www\.)?last\.fm/(?:[a-z]{2}/)?music/.+");

pub struct LastFm {
    key: Option<String>,
}

pub fn complete(track: &&Value) -> bool {
    let info = &track["info"];
    track["encoded"].is_string()
        && ["title", "author", "uri"].iter().all(|key| info[*key].is_string())
        && info["length"].is_number()
}

fn all_tracks(list: &Value) -> Option<&Vec<Value>> {
    list.as_array().filter(|tracks| tracks.iter().all(|track| complete(&track)))
}

fn first_track(result: &Value) -> Option<&Value> {
    match result["loadType"].as_str() {
        Some("track") => Some(&result["data"]).filter(complete),
        Some("playlist") => all_tracks(&result["data"]["tracks"])?.first(),
        _ => None,
    }
}

async fn preferred(app: &App, query: &str) -> Vec<Value> {
    let found = app.sources.search_with_default(app, query).await;
    let tracks = (found["loadType"] == "search").then(|| all_tracks(&found["data"])).flatten();
    tracks.cloned().unwrap_or_default()
}

fn sanitize(raw: &str) -> String {
    let spaced = raw.replace('+', " ");
    js::trim(&decode_component(&spaced).unwrap_or(spaced)).to_owned()
}

fn unescape(text: &str) -> String {
    [("&amp;", "&"), ("&quot;", "\""), ("&#39;", "'"), ("&#x27;", "'"), ("&lt;", "<"), ("&gt;", ">")]
        .iter()
        .fold(text.to_owned(), |text, (entity, plain)| text.replace(entity, plain))
}

fn path_of(url: &str) -> Option<Vec<String>> {
    let parsed = Url::parse(url).ok()?;
    let mut path: Vec<String> = parsed.path().split('/').filter(|part| !part.is_empty()).map(str::to_owned).collect();
    if path.len() > 1 && path[0].len() == 2 && path[1] == "music" {
        path.remove(0);
    }
    (path.len() >= 2 && path[0] == "music").then_some(path)
}

fn info(identifier: &str, seekable: bool, author: &str, title: &str, uri: &str) -> Value {
    json!({
        "identifier": identifier,
        "isSeekable": seekable,
        "author": author,
        "length": 0,
        "isStream": false,
        "position": 0,
        "title": title,
        "uri": uri,
        "artworkUrl": null,
        "isrc": null,
        "sourceName": "lastfm"
    })
}

fn track_result(title: &str, artist: &str, url: &str, plugin: Value) -> Loaded {
    let identifier = if url.is_empty() { format!("{artist} - {title}") } else { url.to_owned() };
    track_of(info(&identifier, true, artist, title, url), plugin)
}

fn collection_result(title: &str, author: &str, url: &str, kind: &str) -> Loaded {
    let identifier = if url.is_empty() { title } else { url };
    track_of(info(identifier, false, author, title, url), json!({"type": kind}))
}

fn rewrap(track: &Value, url: &str, youtube: Option<&str>) -> Loaded {
    let old = &track["info"];
    let stored = match &track["pluginInfo"]["youtubeUrl"] {
        value @ (Value::String(_) | Value::Number(_)) => Some(js::to_text(value)),
        _ => old["uri"].as_str().map(str::to_owned),
    };
    let youtube = youtube.filter(|url| !url.is_empty()).map(str::to_owned).or(stored).unwrap_or_default();
    let mut info = Map::new();
    for key in ["identifier", "isSeekable", "author", "length", "isStream", "position", "title"] {
        info.insert(key.to_owned(), old[key].clone());
    }
    info.insert(String::from("uri"), url.into());
    info.insert(String::from("artworkUrl"), old["artworkUrl"].clone());
    info.insert(String::from("isrc"), old["isrc"].clone());
    info.insert(String::from("sourceName"), "lastfm".into());
    track_of(Value::Object(info), json!({"youtubeUrl": youtube}))
}

fn failed(message: &str, severity: &str) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": severity}})
}

fn results(tracks: Vec<Value>) -> Value {
    if tracks.is_empty() { empty() } else { json!({"loadType": "search", "data": tracks}) }
}

fn mapped(body: &Value, kind: &str) -> Result<Vec<Value>, String> {
    let (matches, list) = match kind {
        "album" => ("albummatches", "album"),
        "artist" => ("artistmatches", "artist"),
        _ => ("trackmatches", "track"),
    };
    let items = body["results"][matches][list].as_array().into_iter().flatten();
    let mut out = Vec::new();
    for item in items {
        let Some(name) = item["name"].as_str() else { continue };
        let url = match &item["url"] {
            value @ (Value::String(_) | Value::Number(_)) => js::to_text(value),
            _ => String::new(),
        };
        if kind == "artist" {
            out.push(collection_result(name, "Last.fm", &url, "artist")?);
            continue;
        }
        let Some(artist) = item["artist"].as_str() else { continue };
        out.push(match kind {
            "album" => collection_result(name, artist, &url, "album")?,
            _ => track_result(name, artist, &url, json!({}))?,
        });
    }
    Ok(out)
}

fn search_page(html: &str) -> Result<Vec<Value>, String> {
    let mut out = Vec::new();
    for found in regex_captures_iter!(
        r#"data-youtube-url="([^"]+)"[\s\S]*?data-track-name="([^"]+)"[\s\S]*?data-track-url="([^"]+)"[\s\S]*?data-artist-name="([^"]+)""#,
        html
    ) {
        let group = |index: usize| unescape(found.get(index).map_or("", |found| found.as_str()));
        let (youtube, title, link, artist) = (group(1), group(2), group(3), group(4));
        let full = if link.starts_with("http") { link } else { format!("https://www.last.fm{link}") };
        let plugin = if youtube.is_empty() { json!({}) } else { json!({"youtubeUrl": youtube}) };
        out.push(track_result(&title, &artist, &full, plugin)?);
    }
    Ok(out)
}

fn youtube_links(html: &str) -> IndexSet<String> {
    let mut links = IndexSet::new();
    if let Some((_, link)) = regex_captures!(r#"header-new-playlink[^>]*href="([^"]*youtube\.com[^"]+)""#, html) {
        links.insert(link.to_owned());
    }
    let watched = lazy_regex::regex!(r"https?://(?:www\.)?youtube\.com/watch\?v=[a-zA-Z0-9_-]+");
    links.extend(watched.find_iter(html).map(|found| found.as_str().to_owned()));
    links
}

impl LastFm {
    pub fn new(config: &Value) -> Self {
        let key = config["apiKey"].as_str().filter(|key| !key.is_empty());
        Self { key: key.map(str::to_owned) }
    }

    async fn find(&self, app: &App, query: &str, kind: &str) -> Loaded {
        let limit = app.setting("search.maxResults").as_f64().filter(|n| *n > 0.0 && n.fract() == 0.0);
        let limit = limit.unwrap_or(10.0);
        let Some(key) = &self.key else {
            if kind != "track" {
                return Ok(failed(
                    "Last.fm API key required for album/artist search. Configure sources.lastfm.apiKey.",
                    "common",
                ));
            }
            let url = format!("https://www.last.fm/search/tracks?q={}", js::encode_uri_component(query));
            let reply = app.net.request(&Call::get(url).http1()).await?;
            if reply.failed() || reply.text().is_empty() {
                let reason = reply.error.unwrap_or_else(|| reply.status.to_string());
                return Ok(failed(&format!("Failed to fetch Last.fm search page: {reason}"), "fault"));
            }
            let mut tracks = search_page(reply.body.as_str().unwrap_or_default())?;
            tracks.truncate(limit as usize);
            return Ok(results(tracks));
        };
        if !matches!(kind, "track" | "album" | "artist") {
            return Ok(failed(&format!("Unsupported Last.fm search type: {kind}"), "common"));
        }
        let url = format!(
            "https://ws.audioscrobbler.com/2.0/?method={kind}.search&{kind}={}&limit={}&api_key={key}&format=json",
            js::encode_uri_component(query),
            js::number_to_string(limit)
        );
        let reply = app.net.request(&Call::get(url).http1()).await?;
        let payload = match reply.body.as_str() {
            Some(text) => serde_json::from_str(text).unwrap_or_default(),
            None => reply.body.clone(),
        };
        if reply.failed() || !payload.is_object() {
            let reason = reply.error.unwrap_or_else(|| reply.status.to_string());
            return Ok(failed(&format!("Last.fm API error: {reason}"), "fault"));
        }
        if payload.get("error").is_some() {
            let message = match &payload["message"] {
                value @ (Value::String(_) | Value::Number(_)) => js::to_text(value),
                _ => String::from("Last.fm API error"),
            };
            return Ok(failed(&message, "fault"));
        }
        Ok(results(mapped(&payload, kind)?))
    }

    async fn track(&self, app: &App, url: &str, artist: &str, full: &str) -> Loaded {
        let core = js::trim(&regex_replace!(r"\s*\(feat\..*?\)"i, full, "")).to_owned();
        let shorter = !core.is_empty() && core != full;
        log!("info", "LastFM", "Resolving track: \"{full}\" by \"{artist}\"");
        let attempts = [
            (shorter, format!("{artist} {core} official audio"), "core+official"),
            (true, format!("{artist} {full} official audio"), "full+official"),
            (shorter, format!("{artist} {core}"), "core title"),
            (true, format!("{artist} {full}"), "full title fallback"),
        ];
        for (_, query, how) in attempts.iter().filter(|(wanted, ..)| *wanted) {
            if let Some(found) = preferred(app, query).await.first() {
                let track = rewrap(found, url, None)?;
                log!("info", "LastFM", "Resolved via {how}: {}", js::to_text(&track["info"]["title"]));
                return Ok(json!({"loadType": "track", "data": track}));
            }
        }
        log!("error", "LastFM", "No tracks found for: \"{full}\" by \"{artist}\"");
        Ok(failed("No matching tracks found for this Last.fm track", "fault"))
    }

    async fn collection(&self, app: &App, url: &str, artist: &str, path: &[String]) -> Loaded {
        let reply = app.net.request(&Call::get(url).http1()).await?;
        if reply.failed() || reply.text().is_empty() {
            let reason = reply.error.unwrap_or_else(|| reply.status.to_string());
            let message = format!("Failed to fetch Last.fm page: {reason}");
            log!("error", "LastFM", "{message}");
            return Ok(failed(&message, "fault"));
        }
        let title =
            path.get(2).map_or_else(|| artist.to_owned(), |part| sanitize(part.strip_prefix('+').unwrap_or(part)));
        let mut tracks = Vec::new();
        for link in youtube_links(reply.body.as_str().unwrap_or_default()) {
            let resolved = app.sources.resolve(app, &link).await?;
            if let Some(found) = first_track(&resolved) {
                tracks.push(rewrap(found, url, Some(&link))?);
            }
        }
        if tracks.is_empty() {
            log!("error", "LastFM", "Failed to resolve unknown tracks from Last.fm album/artist");
            return Ok(failed("Failed to resolve tracks from Last.fm", "fault"));
        }
        let count = tracks.len();
        log!("info", "LastFM", "Resolved playlist: \"{title}\" - \"{artist}\" with {count} tracks");
        let name = format!("{title} - {artist}");
        Ok(json!({
            "loadType": "playlist",
            "data": {"info": {"name": name, "selectedTrack": 0}, "pluginInfo": {}, "tracks": tracks}
        }))
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        if !PAGE.is_match(url) {
            return Ok(empty());
        }
        let Some(path) = path_of(url) else { return Ok(empty()) };
        let artist = sanitize(&path[1]);
        match path.get(2).filter(|part| !part.starts_with('+')) {
            Some(title) => self.track(app, url, &artist, &sanitize(title)).await,
            None => self.collection(app, url, &artist, &path).await,
        }
    }

    async fn stream(&self, app: &App, track: &TrackInfo) -> Loaded {
        let joined = format!("{} {}", track.title, track.author);
        let tracks = preferred(app, js::trim(&joined)).await;
        if tracks.is_empty() {
            return Ok(exception("No matching track found on default source.", "common"));
        }
        let listed: Vec<Value> = tracks
            .iter()
            .map(|found| {
                let info = &found["info"];
                json!({"info": {
                    "title": info["title"],
                    "author": info["author"],
                    "length": info["length"],
                    "uri": info["uri"]
                }})
            })
            .collect();
        let best = matching::best(&listed, track, &matching::Options::default()).and_then(|best| {
            let same = |found: &&Value| ["title", "author"].iter().all(|key| found["info"][*key] == best["info"][*key]);
            tracks.iter().find(same)
        });
        let Some(best) = best else {
            return Ok(exception("No suitable alternative found after filtering.", "common"));
        };
        let stream = app.sources.track_url(app, &info_of(&best["info"]), Want::default(), false).await?;
        let mut result = match stream {
            Value::Object(stream) => stream,
            _ => Map::new(),
        };
        result.insert(String::from("newTrack"), best.clone());
        Ok(Value::Object(result))
    }
}

impl Source for LastFm {
    fn traits(&self) -> Traits {
        Traits { search_terms: &["lfsearch"], patterns: vec![Regex::clone(&PAGE)], priority: 40, ..Traits::default() }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async {
            log!("info", "Sources", "Loaded Last.fm source.");
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, _term: &'a str, kind: &'a str) -> Task<'a, Loaded> {
        async move { self.find(app, query, kind).await }.boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            self.load(app, url).await.or_else(|reason| {
                log!("error", "LastFM", "Exception during resolve: {reason}");
                Ok(failed(&reason, "fault"))
            })
        }
        .boxed()
    }

    fn audio<'a>(&'a self, _app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let source = &request.track.source_name;
            Err(format!("Circular stream resolution detected for source {source}."))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move { self.stream(app, track).await.or_else(|reason| Ok(exception(&reason, "fault"))) }.boxed()
    }
}
