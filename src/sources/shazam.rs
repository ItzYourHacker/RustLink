use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures, regex_find, regex_replace_all};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use url::Url;

use super::{Loaded, Source, Task, Traits, Want, decode_component, empty, found_tracks, info_of, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::matching;
use crate::net::Call;
use crate::track::{self, TrackInfo};

static SONG: Lazy<Regex> = lazy_regex!(r"^https?://(?:www\.)?shazam\.com/song/[0-9]+(?:/[^/?#]+)?/?(?:[?#].*)?$");
const SEARCH: &str = "https://www.shazam.com/services/amapi/v1/catalog/US/search";
const CATALOG_SEARCH: &str = "https://api.music.apple.com/v1/catalog/US/search";
const CATALOG_SONG: &str = "https://api.music.apple.com/v1/catalog/US/songs";
const BROWSE: &str = "https://music.apple.com/us/browse";

pub struct Shazam {
    allow_explicit: bool,
    token: Mutex<Option<String>>,
}

fn text(record: &Value, key: &str) -> Option<String> {
    match record.get(key)? {
        value @ (Value::String(_) | Value::Number(_)) => Some(js::to_text(value)),
        _ => None,
    }
}

fn filled(record: &Value, key: &str) -> Option<String> {
    text(record, key).filter(|value| !value.is_empty())
}

fn parsed(body: Value) -> Value {
    match body.as_str() {
        Some(text) => serde_json::from_str(text).unwrap_or_default(),
        None => body,
    }
}

fn songs(body: &Value) -> impl Iterator<Item = &Value> {
    js::at(body, "results.songs.data").as_array().into_iter().flatten().filter(|item| item.is_object())
}

fn artwork(value: &Value) -> Option<String> {
    let url = filled(value, "url")?;
    Some(url.replacen("{w}", &text(value, "width")?, 1).replacen("{h}", &text(value, "height")?, 1))
}

fn build(item: &Value, uri: Option<&str>, plugin: Value) -> Result<Option<Value>, String> {
    let attributes = &item["attributes"];
    let Some(id) = filled(item, "id").filter(|_| attributes.is_object()) else { return Ok(None) };
    let explicit = text(attributes, "contentRating").as_deref() == Some("explicit");
    let mut address = match uri {
        Some(uri) => uri.to_owned(),
        None => text(attributes, "url").unwrap_or_default(),
    };
    if uri.is_none_or(str::is_empty) && !address.is_empty() {
        let joiner = if address.contains('?') { '&' } else { '?' };
        address.push_str(&format!("{joiner}explicit={explicit}"));
    }
    let length = attributes["durationInMillis"].as_f64().unwrap_or_default();
    let info = json!({
        "identifier": id,
        "isSeekable": true,
        "author": filled(attributes, "artistName").unwrap_or_else(|| String::from("Unknown")),
        "length": track::number(length),
        "isStream": false,
        "position": 0,
        "title": filled(attributes, "name").unwrap_or_else(|| String::from("Unknown")),
        "uri": address,
        "artworkUrl": artwork(&attributes["artwork"]),
        "isrc": text(attributes, "isrc"),
        "sourceName": "shazam",
        "details": []
    });
    track_of(info, plugin).map(Some)
}

fn catalog_call(url: String, token: &str) -> Call {
    Call::get(url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/json")
        .header("Origin", "https://music.apple.com")
        .http1()
}

fn failed(message: &str) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": "fault"}})
}

fn usable(result: &Value) -> &[Value] {
    let complete = |track: &Value| {
        let info = &track["info"];
        track["encoded"].is_string()
            && ["title", "author", "uri"].iter().all(|key| info[*key].is_string())
            && info["length"].is_number()
    };
    let tracks = match result["loadType"].as_str() {
        Some("track") => std::slice::from_ref(&result["data"]),
        _ => found_tracks(result),
    };
    if tracks.iter().all(complete) { tracks } else { &[] }
}

impl Shazam {
    pub fn new(config: &Value) -> Self {
        Self { allow_explicit: config["allowExplicit"].as_bool().unwrap_or(true), token: Mutex::new(None) }
    }

    async fn fetch_token(app: &App) -> Option<String> {
        let page = app.net.request(&Call::get(BROWSE).http1()).await.ok().filter(|reply| reply.status == 200)?;
        let (_, script) = regex_captures!(r#"<script\s+type="module"\s+crossorigin\s+src="([^"]+)""#, page.text())?;
        let script = Call::get(format!("https://music.apple.com{script}")).http1();
        let script = app.net.request(&script).await.ok().filter(|reply| reply.status == 200)?;
        let token = regex_find!(r"ey[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+", script.text())?;
        Some(token.to_owned())
    }

    async fn token(&self, app: &App) -> Option<String> {
        let mut held = self.token.lock().await;
        if held.is_none() {
            *held = Self::fetch_token(app).await;
        }
        held.clone()
    }

    async fn song_by_id(&self, app: &App, id: &str) -> Result<Option<Value>, String> {
        let Some(token) = self.token(app).await else { return Ok(None) };
        let url = format!("{CATALOG_SONG}/{}?l=en-us", js::encode_uri_component(id));
        let reply = app.net.request(&catalog_call(url, &token)).await?;
        if reply.status == 401 {
            *self.token.lock().await = None;
            return Ok(None);
        }
        if reply.failed() {
            return Ok(None);
        }
        let body = parsed(reply.body);
        let mut items = body["data"].as_array().into_iter().flatten();
        Ok(items.find(|item| text(item, "id").as_deref() == Some(id) && item["attributes"].is_object()).cloned())
    }

    async fn by_slug(&self, app: &App, url: &str) -> Option<Value> {
        let token = self.token(app).await?;
        let parsed_url = Url::parse(url).ok()?;
        let parts: Vec<&str> = parsed_url.path().split('/').filter(|part| !part.is_empty()).collect();
        let (id, slug) = (*parts.get(1)?, *parts.get(2)?);
        let words = decode_component(slug).ok()?;
        let words = regex_replace_all!("[-_]+", &words, " ");
        let search = format!("{CATALOG_SEARCH}?limit=5&types=songs&term={}", js::encode_uri_component(&words));
        let reply = app.net.request(&catalog_call(search, &token)).await.ok().filter(|reply| !reply.failed())?;
        let body = parsed(reply.body);
        let song = songs(&body).find(|song| text(song, "id").as_deref() == Some(id))?;
        let track = build(song, None, json!({})).ok()??;
        Some(json!({"loadType": "track", "data": track}))
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        if !SONG.is_match(url) {
            return Ok(empty());
        }
        let clean = url.split(['?', '#']).next().unwrap_or_default();
        let clean = clean.strip_suffix('/').unwrap_or(clean);
        let Some((_, id)) = regex_captures!("/song/([0-9]+)(?:/[^/?#]+)?$", clean) else { return Ok(empty()) };
        if let Some(song) = self.song_by_id(app, id).await? {
            let link = filled(&song["attributes"], "url");
            let plugin = link.map_or_else(|| json!({}), |link| json!({"appleMusicUrl": link}));
            if let Some(track) = build(&song, Some(clean), plugin)? {
                return Ok(json!({"loadType": "track", "data": track}));
            }
        }
        Ok(self.by_slug(app, url).await.unwrap_or_else(empty))
    }

    async fn find(&self, app: &App, query: &str) -> Loaded {
        let query = js::trim(query);
        if query.is_empty() {
            return Ok(empty());
        }
        let limit = app.setting("search.maxResults").as_f64().filter(|n| *n > 0.0 && n.fract() == 0.0);
        let url = format!(
            "{SEARCH}?types=songs&term={}&limit={}",
            js::encode_uri_component(query),
            js::number_to_string(limit.unwrap_or(10.0))
        );
        let reply = app.net.request(&Call::get(url).http1()).await?;
        if reply.failed() {
            return Ok(empty());
        }
        let body = parsed(reply.body);
        let built = songs(&body).filter_map(|song| build(song, None, json!({})).transpose());
        let tracks = built.collect::<Result<Vec<_>, _>>()?;
        Ok(if tracks.is_empty() { empty() } else { json!({"loadType": "search", "data": tracks}) })
    }

    async fn stream(&self, app: &App, track: &TrackInfo) -> Loaded {
        let query = format!("{} {}", track.title, track.author);
        let isrc = track.isrc.as_deref().filter(|isrc| !isrc.is_empty());
        let first = isrc.map_or_else(|| query.clone(), |isrc| format!("\"{isrc}\""));
        let mut found = app.sources.search_with_default(app, &first).await;
        if usable(&found).is_empty() {
            found = app.sources.search_with_default(app, &query).await;
        }
        let tracks = usable(&found);
        if tracks.is_empty() {
            return Ok(failed("No alternative found."));
        }
        let options = matching::Options { allow_explicit: self.allow_explicit, ..matching::Options::default() };
        let Some(best) = matching::best(tracks, track, &options) else {
            return Ok(failed("No suitable match."));
        };
        let same =
            |other: &&Value| ["title", "author", "uri"].iter().all(|key| other["info"][*key] == best["info"][*key]);
        let chosen = tracks.iter().find(same).unwrap_or(best);
        let stream = app.sources.track_url(app, &info_of(&chosen["info"]), Want::default(), false).await?;
        let mut result = serde_json::Map::from_iter([(String::from("newTrack"), chosen.clone())]);
        if let Value::Object(stream) = stream {
            result.extend(stream);
        }
        Ok(Value::Object(result))
    }
}

impl Source for Shazam {
    fn traits(&self) -> Traits {
        Traits {
            search_terms: &["shsearch", "szsearch"],
            patterns: vec![Regex::clone(&SONG)],
            priority: 90,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async { true }.boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move {
            self.find(app, query).await.or_else(|reason| {
                log!("error", "Shazam", "Search failed for {query}: {reason}");
                Ok(failed(&reason))
            })
        }
        .boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            self.load(app, url).await.or_else(|reason| {
                log!("error", "Shazam", "Failed to resolve {url}: {reason}");
                Ok(failed(&reason))
            })
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move {
            self.stream(app, track).await.or_else(|reason| {
                log!("error", "Shazam", "Failed to get track URL: {reason}");
                Ok(failed(&reason))
            })
        }
        .boxed()
    }
}
