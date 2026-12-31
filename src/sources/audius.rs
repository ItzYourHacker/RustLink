use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex};
use serde_json::{Map, Value, json};
use url::Url;

use super::{Audio, Loaded, Source, Task, Traits, Want, decode_component, empty, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::Call;
use crate::streams::{self, StreamRequest};
use crate::track::TrackInfo;

const API: &str = "https://discoveryprovider.audius.co";
const ARTWORK_SIZES: [&str; 3] = ["1000x1000", "480x480", "150x150"];

static TRACK: Lazy<Regex> = lazy_regex!(r"^https?://(?:open\.)?audius\.co/([^/]+)/([^/?#]+)(?:\?.*)?$"i);
static PLAYLIST: Lazy<Regex> = lazy_regex!(r"^https?://(?:open\.)?audius\.co/([^/]+)/playlist/([^/?#]+)(?:\?.*)?$"i);
static ALBUM: Lazy<Regex> = lazy_regex!(r"^https?://(?:open\.)?audius\.co/([^/]+)/album/([^/?#]+)(?:\?.*)?$"i);
static ARTIST: Lazy<Regex> = lazy_regex!(r"^https?://(?:open\.)?audius\.co/([^/?#]+)(?:\?.*)?$"i);

pub struct Audius {
    app_name: Option<String>,
    api_key: Option<String>,
    playlist_limit: String,
    album_limit: String,
}

#[derive(Clone, Copy, PartialEq)]
enum Set {
    Playlist,
    Album,
}

fn problem(message: &str, severity: &str) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": severity}})
}

fn artwork(value: &Value) -> Option<String> {
    let url = match value {
        Value::String(url) if !js::trim(url).is_empty() => url.as_str(),
        Value::Object(_) => {
            ARTWORK_SIZES.iter().find_map(|size| value.get(size)?.as_str().filter(|u| !u.is_empty()))?
        }
        _ => return None,
    };
    Some(if url.starts_with('/') { format!("https://audius.co{url}") } else { url.to_owned() })
}

fn build(data: &Value) -> Result<Option<Value>, String> {
    let id = js::at(data, "id");
    let title = js::at(data, "title");
    if !js::truthy(id) || !js::truthy(title) {
        return Ok(None);
    }
    let author = js::at(data, "user.name");
    let duration = js::at(data, "duration").as_f64().unwrap_or_default();
    let permalink = js::at(data, "permalink");
    let uri = if js::truthy(permalink) {
        format!("https://audius.co{}", js::to_text(permalink))
    } else {
        format!("https://audius.co/track/{}", js::to_text(id))
    };
    let info = json!({
        "identifier": id,
        "isSeekable": true,
        "author": if js::truthy(author) { author.clone() } else { "Unknown".into() },
        "length": crate::track::number(js::round(duration * 1000.0)),
        "isStream": false,
        "position": 0,
        "title": title,
        "uri": uri,
        "artworkUrl": artwork(js::at(data, "artwork")),
        "isrc": null,
        "sourceName": "audius"
    });
    track_of(info, json!({})).map(Some)
}

fn built(data: &Value) -> Result<Vec<Value>, String> {
    let list = data.as_array().ok_or("data.map is not a function")?;
    list.iter().filter_map(|item| build(item).transpose()).collect()
}

fn nothing(data: Option<&Value>) -> bool {
    data.is_none_or(|data| !js::truthy(data) || data.as_array().is_some_and(Vec::is_empty))
}

fn one(data: &Value) -> Result<Value, String> {
    Ok(build(data)?.map_or_else(empty, |track| json!({"loadType": "track", "data": track})))
}

fn collection(name: Value, kind: &str, url: String, art: Option<String>, author: &Value, tracks: Vec<Value>) -> Value {
    let mut plugin = Map::new();
    plugin.insert(String::from("type"), kind.into());
    plugin.insert(String::from("url"), url.into());
    plugin.insert(String::from("artworkUrl"), art.into());
    if let Some(author) = author.get("name") {
        plugin.insert(String::from("author"), author.clone());
    }
    json!({
        "loadType": "playlist",
        "data": {"info": {"name": name, "selectedTrack": 0}, "pluginInfo": plugin, "tracks": tracks}
    })
}

impl Audius {
    pub fn new(config: &Value) -> Self {
        let text = |name: &str| Some(js::at(config, name)).filter(|v| js::truthy(v)).map(js::to_text);
        let limit = |name: &str| {
            let value = js::at(config, name);
            if value.is_null() { String::from("100") } else { js::to_text(value) }
        };
        Self {
            app_name: text("appName"),
            api_key: text("apiKey"),
            playlist_limit: limit("playlistLoadLimit"),
            album_limit: limit("albumLoadLimit"),
        }
    }

    fn signed(&self, url: &str) -> Result<String, String> {
        let mut parsed = Url::parse(url).map_err(|_| String::from("Invalid URL"))?;
        let extra: Vec<(&str, &str)> = [("app_name", &self.app_name), ("apiKey", &self.api_key)]
            .into_iter()
            .filter_map(|(name, value)| Some((name, value.as_deref()?)))
            .collect();
        if extra.is_empty() {
            return Ok(parsed.into());
        }
        let mut pairs: Vec<(String, String)> = parsed.query_pairs().into_owned().collect();
        pairs.retain(|(name, _)| !extra.iter().any(|(wanted, _)| wanted == name));
        pairs.extend(extra.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())));
        parsed.query_pairs_mut().clear().extend_pairs(pairs);
        Ok(parsed.into())
    }

    async fn api(&self, app: &App, endpoint: &str) -> Option<Value> {
        let answer = async {
            let call = Call::get(self.signed(&format!("{API}{endpoint}"))?)
                .header("Accept", "application/json")
                .header("User-Agent", "rustlink")
                .http1();
            app.net.request(&call).await
        };
        match answer.await {
            Ok(reply) if reply.status == 200 => {
                let data = reply.body.get("data").filter(|data| js::truthy(data)).cloned();
                Some(data.unwrap_or(reply.body))
            }
            Ok(reply) => {
                log!("error", "Audius", "Discovery node error: {}", reply.status);
                None
            }
            Err(reason) => {
                log!("error", "Audius", "Request to {endpoint} failed: {reason}");
                None
            }
        }
    }

    async fn search_tracks(&self, app: &App, query: &str) -> Loaded {
        let limit = Some(app.setting("search.maxResults")).filter(|v| js::truthy(v)).map(js::to_text);
        let limit = limit.unwrap_or_else(|| String::from("10"));
        let query = js::encode_uri_component(query);
        let data = self.api(app, &format!("/v1/tracks/search?query={query}&limit={limit}")).await;
        let Some(data) = data.filter(|data| !nothing(Some(data))) else { return Ok(empty()) };
        let tracks = built(&data)?;
        Ok(if tracks.is_empty() { empty() } else { json!({"loadType": "search", "data": tracks}) })
    }

    async fn track(&self, app: &App, artist: &str, slug: &str) -> Loaded {
        let query = js::encode_uri_component(&format!("{artist} {slug}"));
        let data = self.api(app, &format!("/v1/tracks/search?query={query}&limit=10")).await;
        let Some(data) = data.filter(|data| !nothing(Some(data))) else {
            return Ok(problem("Track not found.", "common"));
        };
        let expected = format!("/{artist}/{slug}").to_lowercase();
        let ending = format!("/{}", slug.to_lowercase());
        let list = data.as_array().map(Vec::as_slice).unwrap_or_default();
        let exact = list.iter().find(|item| {
            item.get("permalink")
                .and_then(Value::as_str)
                .map(str::to_lowercase)
                .is_some_and(|link| link == expected || link.ends_with(&ending))
        });
        match exact.or_else(|| list.first()) {
            Some(item) => one(item),
            None => Ok(empty()),
        }
    }

    async fn find_set(&self, app: &App, artist: &str, slug: &str, set: Set) -> Option<Value> {
        let query = js::encode_uri_component(&format!("{artist} {slug}"));
        let data = self.api(app, &format!("/v1/playlists/search?query={query}&limit=10")).await?;
        let list = data.as_array()?;
        let slug = slug.to_lowercase();
        let matches = |item: &&Value| {
            item.get("permalink").and_then(Value::as_str).is_some_and(|link| link.to_lowercase().contains(&slug))
        };
        match set {
            Set::Playlist => list.iter().find(matches).or_else(|| list.first()),
            Set::Album => {
                let album = |item: &&Value| item.get("is_album").is_some_and(js::truthy) && matches(item);
                list.iter().find(album).or_else(|| list.iter().find(matches))
            }
        }
        .cloned()
    }

    async fn set(&self, app: &App, artist: &str, slug: &str, set: Set) -> Loaded {
        let (title, kind, limit) = match set {
            Set::Playlist => ("Playlist", "playlist", &self.playlist_limit),
            Set::Album => ("Album", "album", &self.album_limit),
        };
        let found = self.find_set(app, artist, slug, set).await;
        let Some(found) = found.filter(|found| js::truthy(js::at(found, "id"))) else {
            return Ok(problem(&format!("{title} not found."), "common"));
        };
        let id = js::to_text(js::at(&found, "id"));
        let data = self.api(app, &format!("/v1/playlists/{id}/tracks?limit={limit}")).await;
        let tracks = match data.filter(|data| !nothing(Some(data))) {
            Some(data) => built(&data)?,
            None => Vec::new(),
        };
        if tracks.is_empty() {
            return Ok(problem(&format!("{title} contains no valid tracks."), "common"));
        }
        let name = js::at(&found, "playlist_name");
        log!("info", "Audius", "Successfully loaded {} tracks from {kind} \"{}\".", tracks.len(), js::to_text(name));
        let name = if js::truthy(name) { name.clone() } else { format!("Audius {title}").into() };
        let url = format!("https://audius.co/{artist}/{kind}/{slug}");
        Ok(collection(name, kind, url, artwork(js::at(&found, "artwork")), js::at(&found, "user"), tracks))
    }

    async fn artist(&self, app: &App, artist: &str) -> Loaded {
        let query = js::encode_uri_component(artist);
        let data = self.api(app, &format!("/v1/users/search?query={query}&limit=1")).await;
        let user = data.filter(|data| !nothing(Some(data)));
        let Some(user) = user.as_ref().and_then(|data| data.get(0)).filter(|user| js::truthy(user)) else {
            return Ok(problem("Artist not found.", "common"));
        };
        let id = user.get("id").map_or_else(|| String::from("undefined"), js::to_text);
        let data = self.api(app, &format!("/v1/users/{id}/tracks?limit=50")).await;
        let Some(data) = data.filter(|data| !nothing(Some(data))) else {
            return Ok(problem("Artist has no public tracks.", "common"));
        };
        let tracks = built(&data)?;
        if tracks.is_empty() {
            return Ok(problem("Artist has no valid playable tracks.", "common"));
        }
        let name = js::at(user, "name");
        let shown = if js::truthy(name) { js::to_text(name) } else { artist.to_owned() };
        log!("info", "Audius", "Loaded {} tracks for artist \"{shown}\".", tracks.len());
        let title = format!("{shown}'s Top Tracks").into();
        let url = format!("https://audius.co/{artist}");
        Ok(collection(title, "artist", url, artwork(js::at(user, "profile_picture")), user, tracks))
    }

    async fn route(&self, app: &App, url: &str) -> Loaded {
        let pair = |pattern: &Regex| -> Result<Option<(String, String)>, String> {
            let Some(found) = pattern.captures(url) else { return Ok(None) };
            decode_component(&found[0])?;
            let part = |index: usize| found.get(index).map_or(Ok(String::new()), |m| decode_component(m.as_str()));
            let (first, second) = (part(1)?, part(2)?);
            Ok((!first.is_empty() && !second.is_empty()).then_some((first, second)))
        };
        if let Some((artist, slug)) = pair(&PLAYLIST)? {
            return self.set(app, &artist, &slug, Set::Playlist).await;
        }
        if let Some((artist, slug)) = pair(&ALBUM)? {
            return self.set(app, &artist, &slug, Set::Album).await;
        }
        if let Some((artist, slug)) = pair(&TRACK)? {
            return self.track(app, &artist, &slug).await;
        }
        if let Some(found) = ARTIST.captures(url) {
            decode_component(&found[0])?;
            let handle = decode_component(&found[1])?;
            if !handle.is_empty() {
                return self.artist(app, &handle).await;
            }
        }
        Ok(empty())
    }
}

impl Source for Audius {
    fn traits(&self) -> Traits {
        Traits {
            search_terms: &["ausearch", "sprec"],
            patterns: [&TRACK, &PLAYLIST, &ALBUM, &ARTIST].iter().map(|regex| Regex::clone(regex)).collect(),
            priority: 90,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async {
            log!("info", "Audius", "Audius source initialized successfully.");
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move { self.search_tracks(app, query).await.or_else(|reason| Ok(problem(&reason, "fault"))) }.boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move { self.route(app, url).await.or_else(|reason| Ok(problem(&reason, "fault"))) }.boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let call = Call::get(request.url).http1();
            streams::fetch_typed(app, call, "audio/mpeg", streams::any).await
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, _app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move {
            if track.identifier.is_empty() {
                return Ok(json!({"exception": {"message": "Missing track identifier.", "severity": "fault"}}));
            }
            match self.signed(&format!("{API}/v1/tracks/{}/stream", track.identifier)) {
                Ok(url) => {
                    log!("debug", "Audius", "Resolved stream URL for {}: {url}", track.identifier);
                    Ok(json!({"url": url, "protocol": "http", "format": "mp3", "additionalData": {}}))
                }
                Err(_) => Ok(json!({
                    "exception": {"message": "Failed to construct Audius stream URL.", "severity": "fault"}
                })),
            }
        }
        .boxed()
    }
}
