use std::sync::RwLock;

use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex};
use md5::{Digest, Md5};
use serde_json::{Map, Value, json};
use url::form_urlencoded::Serializer;

use super::songlink::source_of;
use super::{Audio, Loaded, Source, Task, Traits, Want, empty, exception, found_tracks, info_of, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::matching;
use crate::net::{Call, Proxy};
use crate::resuming::Resuming;
use crate::streams::{AudioStream, StreamRequest};
use crate::track::{self, TrackInfo};

static ITEM: Lazy<Regex> = lazy_regex!(
    r"^(?:https?://)?music\.yandex\.(?P<domain>ru|com|kz|by)/(?P<type1>artist|album|track)/(?P<id1>[0-9]+)(?:/(?P<type2>track)/(?P<id2>[0-9]+))?/?(?:[?#].*)?$"i
);
static PLAYLIST: Lazy<Regex> = lazy_regex!(
    r"^(?:https?://)?music\.yandex\.(?P<domain>ru|com|kz|by)/users/(?P<user>[0-9A-Za-z@.-]+)/playlists/(?P<id>[0-9]+)/?(?:[?#].*)?$"i
);
static SHARED: Lazy<Regex> = lazy_regex!(
    r"^(?:https?://)?music\.yandex\.(?P<domain>ru|com|kz|by)/playlists/(?P<uuid>[0-9A-Za-z.-]+)/?(?:[?#].*)?$"i
);
const API: &str = "https://api.music.yandex.net";
const TOKEN_KEY: &str = "yandexmusic_access_token";
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const SIGNING: &str = "XGRlBW9FXlekgbPrRHuSiA";

pub struct YandexMusic {
    configured: Option<String>,
    token: RwLock<String>,
    artist_pages: f64,
    album_pages: f64,
    playlist_pages: f64,
    unavailable: bool,
    explicit: bool,
    proxy: Option<Proxy>,
}

fn filled(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

fn or_text(value: &Value, otherwise: &str) -> String {
    if js::truthy(value) { js::to_text(value) } else { otherwise.to_owned() }
}

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn cover(node: &Value) -> Option<String> {
    let cover = &node["cover"];
    let found = [&node["ogImage"], &node["coverUri"], &cover["uri"], &cover["itemsUri"][0]];
    found.into_iter().find_map(filled).map(|uri| format!("https://{}", uri.replacen("%%", "400x400", 1)))
}

fn artists(node: &Value) -> String {
    let names = node["artists"].as_array().filter(|list| !list.is_empty());
    let joined = names.map(|list| {
        list.iter().map(|artist| filled(&artist["name"]).unwrap_or_default()).collect::<Vec<_>>().join(", ")
    });
    joined.unwrap_or_default()
}

struct Listed {
    title: String,
    author: String,
    length: f64,
    identifier: String,
    seekable: bool,
    uri: String,
    artwork: Option<String>,
    isrc: Option<String>,
}

fn listed(item: Listed) -> Value {
    json!({
        "title": item.title,
        "author": item.author,
        "length": track::number(item.length),
        "identifier": item.identifier,
        "isSeekable": item.seekable,
        "isStream": false,
        "uri": item.uri,
        "artworkUrl": item.artwork,
        "isrc": item.isrc,
        "sourceName": "yandexmusic",
        "position": 0
    })
}

fn summary(node: &Value, kind: &str) -> Loaded {
    let id = node.get("id").map_or_else(|| String::from("undefined"), js::to_text);
    let item = match kind {
        "album" => Listed {
            title: or_text(&node["title"], "Unknown Album"),
            author: Some(artists(node)).filter(|names| !names.is_empty()).unwrap_or_else(|| "Unknown Artist".into()),
            length: 0.0,
            uri: format!("https://music.yandex.com/album/{id}"),
            identifier: id,
            seekable: true,
            artwork: cover(node),
            isrc: None,
        },
        "artist" => Listed {
            title: or_text(&node["name"], "Unknown Artist"),
            author: String::from("Yandex Music"),
            length: 0.0,
            uri: format!("https://music.yandex.com/artist/{id}"),
            identifier: id,
            seekable: false,
            artwork: cover(node),
            isrc: None,
        },
        _ => {
            let owner = js::at(node, "owner");
            let name = filled(&owner["name"]).or_else(|| filled(&owner["login"])).unwrap_or("Unknown");
            let login = filled(&owner["login"]).unwrap_or("unknown");
            let number = node.get("kind").map_or_else(|| String::from("undefined"), js::to_text);
            Listed {
                title: or_text(&node["title"], "Yandex Music Playlist"),
                author: name.to_owned(),
                length: 0.0,
                uri: format!("https://music.yandex.com/users/{login}/playlists/{number}"),
                identifier: number,
                seekable: true,
                artwork: cover(node),
                isrc: None,
            }
        }
    };
    track_of(listed(item), json!({"type": kind}))
}

fn playlist(name: String, kind: &str, tracks: Vec<Value>) -> Value {
    let data = json!({"info": {"name": name, "selectedTrack": 0}, "pluginInfo": {"type": kind}, "tracks": tracks});
    json!({"loadType": "playlist", "data": data})
}

fn fill(info: &mut Value, key: &str, value: &Value) {
    if !js::truthy(&info[key]) && js::truthy(value) {
        info[key] = value.clone();
    }
}

fn weak_artwork(info: &Value) -> bool {
    info["artworkUrl"].as_str().is_none_or(|url| url.is_empty() || url.contains("yandex.net"))
}

fn without_length(info: &Value) -> bool {
    info["length"].as_f64().is_none_or(|length| length <= 0.0)
}

fn apply_shared(info: &mut Value, data: &Value) {
    let id = js::to_text(&data["entityUniqueId"]);
    let entity = &data["entitiesByUniqueId"][id.as_str()];
    if !js::truthy(entity) {
        return;
    }
    fill(info, "title", &entity["title"]);
    fill(info, "author", &entity["artistName"]);
    if js::truthy(&entity["duration"]) && without_length(info) {
        let seconds = js::parse_number(&js::to_text(&entity["duration"]));
        info["length"] = track::number(js::round(seconds * 1000.0));
    }
    if js::truthy(&entity["thumbnailUrl"]) && weak_artwork(info) {
        info["artworkUrl"] = entity["thumbnailUrl"].clone();
    }
    fill(info, "isrc", &entity["isrc"]);
}

fn apply_external(info: &mut Value, other: &Value) {
    fill(info, "title", &other["title"]);
    fill(info, "author", &other["author"]);
    if without_length(info) {
        info["length"] = other["length"].clone();
    }
    fill(info, "isrc", &other["isrc"]);
    if weak_artwork(info) && js::truthy(&other["artworkUrl"]) {
        info["artworkUrl"] = other["artworkUrl"].clone();
    }
}

fn address(path: &str, params: &[(&str, String)]) -> String {
    let mut query = Serializer::new(String::new());
    query.extend_pairs(params.iter().map(|(name, value)| (*name, value.as_str())));
    let query = query.finish();
    if query.is_empty() { format!("{API}{path}") } else { format!("{API}{path}?{query}") }
}

fn failed(message: &str, severity: &str) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": severity}})
}

impl YandexMusic {
    pub fn new(config: &Value) -> Self {
        let pages = |name: &str| config[name].as_f64().unwrap_or(1.0).max(1.0);
        let proxy = [js::at(config, "network.proxy"), &config["proxy"]].into_iter().find(|proxy| !proxy.is_null());
        let proxy = proxy.and_then(|proxy| {
            let text = |name: &str| proxy[name].as_str().unwrap_or_default().to_owned();
            filled(&proxy["url"]).map(|url| Proxy {
                url: url.to_owned(),
                kind: None,
                username: text("username"),
                password: text("password"),
            })
        });
        Self {
            configured: filled(&config["accessToken"]).map(str::to_owned),
            token: RwLock::default(),
            artist_pages: pages("artistLoadLimit"),
            album_pages: pages("albumLoadLimit"),
            playlist_pages: pages("playlistLoadLimit"),
            unavailable: js::truthy(&config["allowUnavailable"]),
            explicit: config["allowExplicit"].as_bool().unwrap_or(true),
            proxy,
        }
    }

    fn token(&self) -> String {
        self.token.read().map(|token| token.clone()).unwrap_or_default()
    }

    async fn api(&self, app: &App, path: &str, params: &[(&str, String)]) -> Loaded {
        let call = Call::get(address(path, params))
            .header("Accept", "application/json")
            .header("Authorization", format!("OAuth {}", self.token()))
            .header("User-Agent", "Yandex-Music-API")
            .header("X-Yandex-Music-Client", "YandexMusicAndroid/24023621")
            .http1()
            .via(self.proxy.clone());
        let reply = app.net.request(&call).await?;
        if reply.status != 200 {
            return Err(format!("Yandex API returned HTTP {} for {path}", reply.status));
        }
        Ok(reply.body)
    }

    fn parse(&self, node: &Value, domain: &str) -> Result<Option<Value>, String> {
        if !js::truthy(node) || (node["available"] == false && !self.unavailable) {
            return Ok(None);
        }
        let album = node["albums"].get(0).filter(|album| js::truthy(album));
        let podcast = node["major"]["name"] == "PODCASTS";
        let author = match album.and_then(|album| filled(&album["title"])).filter(|_| podcast) {
            Some(title) => title.to_owned(),
            None if node["artists"].as_array().is_some_and(|list| !list.is_empty()) => artists(node),
            None => String::from("Unknown Artist"),
        };
        let id = node.get("id").map_or_else(|| String::from("undefined"), js::to_text);
        let duration = &node["durationMs"];
        let length = if js::truthy(duration) { js::parse_number(&js::to_text(duration)) } else { 0.0 };
        let info = listed(Listed {
            title: or_text(&node["title"], "Unknown Title"),
            author,
            length: js::round(length),
            uri: format!("https://music.yandex.{domain}/track/{id}"),
            identifier: id,
            seekable: true,
            artwork: cover(node),
            isrc: filled(&node["isrc"]).map(str::to_owned),
        });
        let plugin = json!({
            "albumName": album.and_then(|album| filled(&album["title"])),
            "albumUrl": album.map(|album| {
                format!("https://music.yandex.{domain}/album/{}", js::to_text(&album["id"]))
            }),
            "unavailable": node["available"] == false
        });
        track_of(info, plugin).map(Some)
    }

    fn parse_all<'a>(&self, list: impl Iterator<Item = &'a Value>, domain: &str) -> Result<Vec<Value>, String> {
        let nodes = list.map(|item| if js::truthy(&item["track"]) { &item["track"] } else { item });
        nodes.filter_map(|node| self.parse(node, domain).transpose()).collect()
    }

    async fn platforms(app: &App, links: &Map<String, Value>) -> Vec<(String, &'static str, String)> {
        let order: Vec<&str> = match app.sources.songlink(app).await {
            Some(songlink) => songlink.order(links),
            None => links.keys().map(String::as_str).collect(),
        };
        let mut usable = Vec::new();
        for platform in order {
            let link = links.get(platform).and_then(|link| filled(&link["url"]));
            let (Some(link), Some(source)) = (link, source_of(platform)) else { continue };
            let enabled = js::truthy(&app.setting("sources")[source]["enabled"]);
            if enabled && app.sources.has(app, source).await {
                usable.push((platform.to_owned(), source, link.to_owned()));
            }
        }
        usable
    }

    async fn through_songlink(&self, app: &App, url: &str) -> Option<Value> {
        let data = app.sources.songlink(app).await?.data(app, url).await?;
        let links = data["linksByPlatform"].as_object()?;
        for (_, source, link) in Self::platforms(app, links).await {
            let result = app.sources.resolve_on(app, source, &link).await?;
            let mut result = match result {
                Ok(result) => result,
                Err(reason) => {
                    log!("debug", "YandexMusic", "Song.link resolution failure: {reason}");
                    return None;
                }
            };
            if !matches!(result["loadType"].as_str(), Some("track" | "playlist")) {
                continue;
            }
            let mut shared = Map::new();
            for key in ["pageUrl", "entityUniqueId", "linksByPlatform"] {
                if let Some(value) = data.get(key) {
                    shared.insert(key.to_owned(), value.clone());
                }
            }
            if let Some(held) = result.get_mut("data").and_then(Value::as_object_mut) {
                let mut plugin = held.get("pluginInfo").and_then(Value::as_object).cloned().unwrap_or_default();
                plugin.insert(String::from("songlink"), shared.into());
                plugin.insert(String::from("originalUrl"), url.into());
                plugin.insert(String::from("mirrorSource"), source.into());
                held.insert(String::from("pluginInfo"), plugin.into());
            }
            return Some(result);
        }
        None
    }

    async fn otherwise(&self, app: &App, url: &str) -> Value {
        self.through_songlink(app, url).await.unwrap_or_else(empty)
    }

    async fn enrich(&self, app: &App, info: &mut Value, data: &Value) {
        let Some(links) = data["linksByPlatform"].as_object() else { return };
        for (_, source, link) in Self::platforms(app, links).await {
            let Some(Ok(result)) = app.sources.resolve_on(app, source, &link).await else { continue };
            let candidate = match result["loadType"].as_str() {
                Some("error") => continue,
                Some("track") => &result["data"],
                _ => &result["data"]["tracks"][0],
            };
            if js::truthy(&candidate["info"]) {
                apply_external(info, &candidate["info"]);
                if js::truthy(&info["length"]) && js::truthy(&info["isrc"]) {
                    break;
                }
            }
        }
    }

    async fn track(&self, app: &App, id: &str, domain: &str) -> Loaded {
        let fallback = format!("https://song.link/ya/{id}");
        let data = match self.api(app, &format!("/tracks/{id}"), &[]).await {
            Ok(data) => data,
            Err(reason) => {
                log!("warn", "YandexMusic", "Direct track lookup failed: {reason}. Attempting Song.link fallback.");
                return Ok(self.otherwise(app, &fallback).await);
            }
        };
        let node = &data["result"][0];
        if !js::truthy(node) || (node["available"] == false && !self.unavailable) {
            return Ok(self.otherwise(app, &fallback).await);
        }
        let Some(mut track) = self.parse(node, domain)? else { return Ok(empty()) };
        let shared = match app.sources.songlink(app).await {
            Some(songlink) => songlink.data(app, &fallback).await,
            None => None,
        };
        if let Some(shared) = shared {
            let mut info = track["info"].clone();
            apply_shared(&mut info, &shared);
            self.enrich(app, &mut info, &shared).await;
            let plugin = track["pluginInfo"].clone();
            track = track_of(info, plugin)?;
        }
        Ok(json!({"loadType": "track", "data": track}))
    }

    async fn album(&self, app: &App, id: &str, domain: &str) -> Loaded {
        let fallback = format!("https://album.link/ya/{id}");
        let size = [("page-size", js::number_to_string(50.0 * self.album_pages))];
        let data = match self.api(app, &format!("/albums/{id}/with-tracks"), &size).await {
            Ok(data) => data,
            Err(reason) => {
                log!("warn", "YandexMusic", "Direct album lookup failed: {reason}. Attempting Song.link fallback.");
                return Ok(self.otherwise(app, &fallback).await);
            }
        };
        let album = &data["result"];
        let Some(volumes) = album["volumes"].as_array().filter(|volumes| !volumes.is_empty()) else {
            return Ok(self.otherwise(app, &fallback).await);
        };
        let mut tracks = Vec::new();
        for node in volumes.iter().flat_map(items) {
            tracks.extend(self.parse(node, domain)?);
        }
        if tracks.is_empty() {
            return Ok(empty());
        }
        Ok(playlist(or_text(&album["title"], "Yandex Music Album"), "album", tracks))
    }

    async fn artist(&self, app: &App, id: &str, domain: &str) -> Loaded {
        let size = [("page-size", js::number_to_string(10.0 * self.artist_pages))];
        let data = match self.api(app, &format!("/artists/{id}/tracks"), &size).await {
            Ok(data) => data,
            Err(reason) => {
                log!("warn", "YandexMusic", "Artist tracks lookup failed: {reason}. Attempting fallback.");
                return Ok(self.otherwise(app, &format!("https://artist.link/ya/{id}")).await);
            }
        };
        let tracks = self.parse_all(items(&data["result"]["tracks"]), domain)?;
        if tracks.is_empty() {
            return Ok(empty());
        }
        let found = self.api(app, &format!("/artists/{id}"), &[]).await?;
        let name = or_text(js::at(&found, "result.artist.name"), "Unknown Artist");
        Ok(playlist(format!("{name}'s Top Tracks"), "artist", tracks))
    }

    async fn listing(&self, app: &App, path: &str, page: &str, label: &str, domain: &str) -> Loaded {
        let params =
            [("page-size", js::number_to_string(100.0 * self.playlist_pages)), ("rich-tracks", String::from("true"))];
        let data = match self.api(app, path, &params).await {
            Ok(data) => data,
            Err(reason) => {
                log!("warn", "YandexMusic", "{label} failed: {reason}. Attempting Song.link fallback.");
                return Ok(self.otherwise(app, page).await);
            }
        };
        let result = &data["result"];
        let tracks = self.parse_all(items(&result["tracks"]), domain)?;
        if tracks.is_empty() {
            return Ok(empty());
        }
        let owner = &result["owner"];
        let owner = filled(&owner["name"]).or_else(|| filled(&owner["login"])).unwrap_or("Unknown");
        let title = if js::to_text(&result["kind"]) == "3" {
            format!("{owner}'s Liked Songs")
        } else {
            or_text(&result["title"], "Yandex Music Playlist")
        };
        Ok(playlist(title, "playlist", tracks))
    }

    async fn open(&self, app: &App, url: &str) -> Loaded {
        if let Some(found) = ITEM.captures(url) {
            let group = |name: &str| found.name(name).map(|found| found.as_str());
            let (domain, kind, first) =
                (group("domain").unwrap_or_default(), group("type1"), group("id1").unwrap_or_default());
            match (kind, group("type2"), group("id2")) {
                (Some("album"), Some("track"), Some(second)) => return self.track(app, second, domain).await,
                (Some("album"), ..) => return self.album(app, first, domain).await,
                (Some("artist"), ..) => return self.artist(app, first, domain).await,
                (Some("track"), ..) => return self.track(app, first, domain).await,
                _ => {}
            }
        }
        if let Some(found) = PLAYLIST.captures(url) {
            let group = |name: &str| found.name(name).map(|found| found.as_str()).unwrap_or_default();
            let (user, id, domain) = (group("user"), group("id"), group("domain"));
            let page = format!("https://music.yandex.{domain}/users/{user}/playlists/{id}");
            let path = format!("/users/{user}/playlists/{id}");
            return self.listing(app, &path, &page, "Playlist lookup", domain).await;
        }
        if let Some(found) = SHARED.captures(url) {
            let group = |name: &str| found.name(name).map(|found| found.as_str()).unwrap_or_default();
            let (uuid, domain) = (group("uuid"), group("domain"));
            let page = format!("https://music.yandex.{domain}/playlists/{uuid}");
            return self.listing(app, &format!("/playlist/{uuid}"), &page, "Playlist UUID lookup", domain).await;
        }
        Ok(empty())
    }

    async fn find(&self, app: &App, query: &str, kind: &str) -> Loaded {
        if self.token().is_empty() {
            return Ok(failed("Yandex Music access token is required for search.", "common"));
        }
        let params = [("text", query.to_owned()), ("type", String::from("all")), ("page", String::from("0"))];
        let search = async {
            let data = self.api(app, "/search", &params).await?;
            if !js::truthy(&data) {
                return Ok(empty());
            }
            let limit = app.setting("search.maxResults").as_u64().filter(|n| *n > 0).unwrap_or(10) as usize;
            let results = match kind {
                "album" | "artist" | "playlist" => {
                    let listed = items(&data[format!("{kind}s").as_str()]["results"]);
                    let available = listed.filter(|item| self.unavailable || js::truthy(&item["available"]));
                    available.take(limit).map(|item| summary(item, kind)).collect::<Result<Vec<_>, _>>()?
                }
                _ => {
                    let mut tracks = self.parse_all(items(&data["tracks"]["results"]), "com")?;
                    tracks.truncate(limit);
                    tracks
                }
            };
            Ok::<_, String>(if results.is_empty() { empty() } else { json!({"loadType": "search", "data": results}) })
        };
        search.await.or_else(|reason| Ok(failed(&reason, "fault")))
    }

    async fn recommend(&self, app: &App, query: &str) -> Loaded {
        if self.token().is_empty() {
            return Ok(failed("Yandex Music access token is required for recommendations.", "common"));
        }
        let mut id = query.to_owned();
        if query.is_empty() || !query.bytes().all(|byte| byte.is_ascii_digit()) {
            let found = self.find(app, query, "track").await?;
            let Some(first) = found_tracks(&found).first() else { return Ok(empty()) };
            id = js::to_text(&first["info"]["identifier"]);
        }
        let data = self.api(app, &format!("/tracks/{id}/similar"), &[]).await?;
        let tracks = self.parse_all(items(&data["similarTracks"]), "com")?;
        if tracks.is_empty() {
            return Ok(empty());
        }
        let data = json!({
            "info": {"name": "Yandex Music Recommendations", "selectedTrack": 0},
            "pluginInfo": {"type": "recommendations"},
            "tracks": tracks
        });
        Ok(json!({"loadType": "playlist", "data": data}))
    }

    async fn download(&self, app: &App, id: &str) -> Result<String, String> {
        let data = self.api(app, &format!("/tracks/{id}/download-info"), &[]).await?;
        let list = data["result"].as_array().filter(|list| !list.is_empty());
        let list = list.ok_or_else(|| format!("No download info available for track {id}"))?;
        let rate = |item: &Value| item["bitrateInKbps"].as_f64().unwrap_or_default();
        let best = list.iter().filter(|item| item["codec"] == "mp3").rev().max_by(|a, b| rate(a).total_cmp(&rate(b)));
        let link = best.and_then(|item| filled(&item["downloadInfoUrl"]));
        let link = link.ok_or_else(|| format!("No high-quality MP3 source found for track {id}"))?;
        let call = Call::get(link).header("Authorization", format!("OAuth {}", self.token())).http1();
        let reply = app.net.request(&call).await?;
        if reply.status != 200 {
            return Err(format!("Download failed with HTTP {}", reply.status));
        }
        let xml = match reply.body.as_str() {
            Some(text) => text.to_owned(),
            None => js::stringify(&reply.body),
        };
        let tag = |name: &str| {
            let pattern = Regex::new(&format!("<{name}>([^<]+)</{name}>")).ok()?;
            Some(pattern.captures(&xml)?.get(1)?.as_str().to_owned())
        };
        let (Some(host), Some(path), Some(time), Some(salt)) = (tag("host"), tag("path"), tag("ts"), tag("s")) else {
            return Err(String::from("Malformed download-info XML response."));
        };
        let signed = format!("{SIGNING}{path}{salt}");
        let digest: String = Md5::digest(signed.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect();
        Ok(format!("https://{host}/get-mp3/{digest}/{time}{path}"))
    }

    async fn mirrored(&self, app: &App, track: &TrackInfo) -> Result<Option<Value>, String> {
        let joined = format!("{} {}", track.title, track.author);
        let query = js::trim(&joined);
        let isrc = track.isrc.as_deref().filter(|isrc| !isrc.is_empty());
        let first = isrc.map_or_else(|| query.to_owned(), |isrc| format!("\"{isrc}\""));
        let mut found = app.sources.search_with_default(app, &first).await;
        if found_tracks(&found).is_empty() {
            found = app.sources.search_with_default(app, query).await;
        }
        let options = matching::Options { allow_explicit: self.explicit, ..matching::Options::default() };
        let Some(best) = matching::best(found_tracks(&found), track, &options) else { return Ok(None) };
        let stream = app.sources.track_url(app, &info_of(&best["info"]), Want::default(), false).await?;
        let mut result = Map::from_iter([(String::from("newTrack"), json!({"info": best["info"]}))]);
        if let Value::Object(stream) = stream {
            result.extend(stream);
        }
        Ok(Some(result.into()))
    }

    async fn stream(&self, app: &App, track: &TrackInfo) -> Loaded {
        if self.token().is_empty() {
            return Ok(exception("Yandex Music token required for stream resolution.", "common"));
        }
        match self.download(app, &track.identifier).await {
            Ok(url) => Ok(json!({"url": url, "protocol": "https", "format": "mp3"})),
            Err(reason) => {
                log!("error", "YandexMusic", "Failed to obtain download URL: {reason}");
                match self.mirrored(app, track).await {
                    Ok(Some(result)) => Ok(result),
                    Ok(None) => Ok(exception(&reason, "fault")),
                    Err(other) => Ok(exception(&other, "fault")),
                }
            }
        }
    }
}

impl Source for YandexMusic {
    fn traits(&self) -> Traits {
        Traits {
            search_terms: &["ymsearch", "ymrec"],
            patterns: vec![Regex::clone(&ITEM), Regex::clone(&PLAYLIST), Regex::clone(&SHARED)],
            priority: 85,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, app: &'a App) -> Task<'a, bool> {
        async move {
            let cached = app.credentials.get(TOKEN_KEY).as_ref().and_then(filled).map(str::to_owned);
            let Some(token) = self.configured.clone().or_else(|| cached.clone()) else {
                log!(
                    "warn",
                    "YandexMusic",
                    "Missing access token. API resolution disabled; falling back to Song.link."
                );
                return true;
            };
            if self.configured.is_some() && self.configured != cached {
                app.credentials.set(TOKEN_KEY, token.clone().into(), DAY_MS);
            }
            if let Ok(mut held) = self.token.write() {
                *held = token;
            }
            log!("info", "YandexMusic", "Yandex Music source primed with access token.");
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, term: &'a str, kind: &'a str) -> Task<'a, Loaded> {
        async move {
            if term == "ymrec" { self.recommend(app, query).await } else { self.find(app, query, kind).await }
        }
        .boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            let clean = url.split(['?', '#']).next().unwrap_or_default();
            if clean.is_empty() {
                return Ok(empty());
            }
            if self.token().is_empty() {
                return Ok(self.otherwise(app, clean).await);
            }
            self.open(app, clean).await.or_else(|reason| Ok(failed(&reason, "fault")))
        }
        .boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let call = Call::get(request.url).via(self.proxy.clone()).http1();
            let response = app.net.stream(&call).await?;
            let status = response.status().as_u16();
            if !matches!(status, 200 | 206) {
                return Err(format!("HTTP {status} on stream fetch."));
            }
            let resuming = Resuming::new(app, call.to(response.url().as_str())).refreshing(app, request.track);
            Ok(AudioStream::new(resuming.start(response), Some(String::from("audio/mpeg"))))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move { self.stream(app, track).await }.boxed()
    }
}
