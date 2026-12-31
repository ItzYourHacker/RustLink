use std::sync::RwLock;

use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures};
use md5::{Digest, Md5};
use serde_json::{Map, Value, json};
use url::form_urlencoded::Serializer;

use super::{Loaded, Source, Task, Traits, Want, empty, exception, found_tracks, info_of, lenient_base64, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::matching;
use crate::net::{Call, Payload};
use crate::track::{self, TrackInfo};

static LINK: Lazy<Regex> = lazy_regex!(
    r"https?://(?:www\.|play\.|open\.)?qobuz\.com/(?:(?:[a-z]{2}-[a-z]{2}/)?(track|album|playlist|artist)/(?:.+?/)?([a-zA-Z0-9]+)|(playlist)/([0-9]+))"
);
const API: &str = "https://www.qobuz.com/api.json/0.2";
const PLAYER: &str = "https://play.qobuz.com";
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Default, Clone)]
struct Keys {
    app_id: String,
    secret: String,
}

pub struct Qobuz {
    token: Option<String>,
    format: String,
    allow_explicit: bool,
    keys: RwLock<Keys>,
}

fn filled(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

fn app_secret(bundle: &str) -> Option<String> {
    let (_, seed, zone) = regex_captures!(r#"\):[a-z]\.initialSeed\("(.*?)",window\.utimezone\.(.*?)\)"#, bundle)?;
    if seed.is_empty() {
        return None;
    }
    let mut letters = zone.chars();
    let zone = format!("{}{}", letters.next()?.to_uppercase(), letters.as_str().to_lowercase());
    let extras = Regex::new(&format!(r#"timezones:\[.*?name:.*?/{zone}",info:"(.*?)",extras:"(.*?)""#)).ok()?;
    let found = extras.captures(bundle)?;
    let joined = format!("{seed}{}{}", &found[1], &found[2]);
    let kept = joined.get(..joined.len().saturating_sub(44))?;
    Some(String::from_utf8_lossy(&lenient_base64(kept)).into_owned())
}

fn address(path: &str, params: &[(&str, String)]) -> String {
    let mut query = Serializer::new(String::new());
    query.extend_pairs(params.iter().map(|(name, value)| (*name, value.as_str())));
    let query = query.finish();
    if query.is_empty() { format!("{API}{path}") } else { format!("{API}{path}?{query}") }
}

fn build(item: &Value) -> Result<Value, String> {
    let id = item.get("id").map_or_else(|| String::from("undefined"), js::to_text);
    let author = filled(js::at(item, "artist.name")).or_else(|| filled(js::at(item, "performer.name")));
    let artwork = filled(js::at(item, "album.image.large")).or_else(|| filled(js::at(item, "album.image.small")));
    let info = json!({
        "identifier": id,
        "isSeekable": true,
        "author": author.unwrap_or("Unknown Artist"),
        "length": track::number(item["duration"].as_f64().unwrap_or_default() * 1000.0),
        "isStream": false,
        "position": 0,
        "title": filled(&item["title"]).unwrap_or("Unknown Title"),
        "uri": format!("https://open.qobuz.com/track/{id}"),
        "artworkUrl": artwork,
        "isrc": filled(&item["isrc"]),
        "sourceName": "qobuz"
    });
    track_of(info, json!({}))
}

fn build_all<'a>(items: impl IntoIterator<Item = &'a Value>) -> Result<Vec<Value>, String> {
    items.into_iter().map(build).collect()
}

fn records(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten().filter(|item| item.is_object())
}

fn playlist(name: String, tracks: Vec<Value>) -> Value {
    let data = json!({"info": {"name": name, "selectedTrack": 0}, "tracks": tracks, "pluginInfo": {}});
    json!({"loadType": "playlist", "data": data})
}

fn complete(info: &Value) -> Option<Value> {
    let text = ["identifier", "author", "title", "uri", "sourceName"].iter().all(|key| info[*key].is_string());
    let flags = ["isSeekable", "isStream"].iter().all(|key| info[*key].is_boolean());
    let numbers = ["length", "position"].iter().all(|key| info[*key].is_number());
    (text && flags && numbers).then(|| {
        json!({
            "identifier": info["identifier"],
            "isSeekable": info["isSeekable"],
            "author": info["author"],
            "length": info["length"],
            "isStream": info["isStream"],
            "position": info["position"],
            "title": info["title"],
            "uri": info["uri"],
            "artworkUrl": filled(&info["artworkUrl"]),
            "isrc": filled(&info["isrc"]),
            "sourceName": info["sourceName"]
        })
    })
}

impl Qobuz {
    pub fn new(config: &Value) -> Self {
        Self {
            token: config["userToken"].as_str().map(str::to_owned),
            format: filled(&config["formatId"]).unwrap_or("5").to_owned(),
            allow_explicit: config["allowExplicit"].as_bool().unwrap_or(true),
            keys: RwLock::default(),
        }
    }

    fn keys(&self) -> Keys {
        self.keys.read().map(|keys| keys.clone()).unwrap_or_default()
    }

    fn token(&self) -> &str {
        self.token.as_deref().unwrap_or_default()
    }

    async fn bundle(app: &App) -> Option<String> {
        let fetch = |url: String| async move {
            match app.net.request(&Call::get(url).http1()).await {
                Ok(reply) => reply.body.as_str().filter(|body| !body.is_empty()).map(str::to_owned),
                Err(reason) => {
                    log!("error", "Qobuz", "Error fetching bundle.js: {reason}");
                    None
                }
            }
        };
        let page = fetch(format!("{PLAYER}/login")).await?;
        let (_, script) =
            regex_captures!(r#"<script src="(/resources/[0-9]+\.[0-9]+\.[0-9]+-[a-z][0-9]{3}/bundle\.js)""#, &page)?;
        fetch(format!("{PLAYER}{script}")).await
    }

    async fn prepare(&self, app: &App) -> bool {
        let held = |key: &str| app.credentials.get(key).filter(|value| !value.is_null());
        let cached_id = held("qobuz_app_id").as_ref().and_then(filled).map(str::to_owned);
        let cached_secret = held("qobuz_app_secret").as_ref().and_then(filled).map(str::to_owned);
        let cached_token = held("qobuz_user_token").as_ref().and_then(filled).map(str::to_owned);
        let has_token = self.token.as_deref().is_some_and(|token| !token.is_empty());
        let (keys, how) = match (cached_id, cached_secret) {
            (Some(app_id), Some(secret)) if cached_token == self.token => (Keys { app_id, secret }, "cache"),
            _ => {
                let Some(bundle) = Self::bundle(app).await else {
                    log!("error", "Qobuz", "Failed to fetch bundle.js content.");
                    return false;
                };
                let app_id = regex_captures!(r#"production:\{api:\{appId:"(.*?)""#, &bundle)
                    .map(|(_, id)| id.to_owned())
                    .filter(|id| !id.is_empty());
                let secret = app_secret(&bundle).filter(|secret| !secret.is_empty());
                let (Some(app_id), Some(secret)) = (app_id, secret) else {
                    log!("error", "Qobuz", "Failed to extract appId or appSecret.");
                    return false;
                };
                app.credentials.set("qobuz_app_id", app_id.clone().into(), DAY_MS);
                app.credentials.set("qobuz_app_secret", secret.clone().into(), DAY_MS);
                app.credentials.set("qobuz_user_token", self.token.clone().into(), DAY_MS);
                (Keys { app_id, secret }, "bundle")
            }
        };
        if how == "cache" {
            log!("info", "Qobuz", "Loaded credentials from cache (UserToken: {has_token})");
        } else {
            log!("info", "Qobuz", "Initialized with appId: {} (UserToken: {has_token})", keys.app_id);
        }
        if let Ok(mut held) = self.keys.write() {
            *held = keys;
        }
        true
    }

    async fn api(&self, app: &App, path: &str, params: &[(&str, String)], body: Option<Value>) -> Option<Value> {
        let url = address(path, params);
        let mut call =
            Call::get(url).header("x-app-id", self.keys().app_id).header("x-user-auth-token", self.token()).http1();
        if let Some(body) = body {
            call.method = http::Method::POST;
            call.payload = Payload::Json(body);
            call = call.plain();
        }
        let reply = match app.net.request(&call).await {
            Ok(reply) => reply,
            Err(reason) => {
                log!("error", "Qobuz", "Request failed on {path}: {reason}");
                return None;
            }
        };
        if reply.status != 200 {
            log!("debug", "Qobuz", "API Error ({}) on {path}: {}", reply.status, js::stringify(&reply.body));
            return None;
        }
        let body = match reply.body.as_str() {
            Some(text) => serde_json::from_str(text).ok()?,
            None => reply.body,
        };
        body.is_object().then_some(body)
    }

    async fn all_tracks(
        &self,
        app: &App,
        path: &str,
        params: &[(&str, String)],
        first: &Value,
        max: f64,
    ) -> Vec<Value> {
        let mut items: Vec<Value> = records(&first["items"]).cloned().collect();
        let total = first["total"].as_f64().unwrap_or(items.len() as f64).min(max);
        let mut offset = items.len();
        while (items.len() as f64) < total {
            let limit = 50.0_f64.min(total - items.len() as f64);
            let mut query = params.to_vec();
            query.push(("limit", js::number_to_string(limit)));
            query.push(("offset", offset.to_string()));
            let data = self.api(app, path, &query, None).await.unwrap_or_default();
            let batch: Vec<Value> = records(js::at(&data, "tracks.items")).cloned().collect();
            let count = batch.len();
            items.extend(batch);
            offset += count;
            if count == 0 || (count as f64) < limit {
                break;
            }
        }
        items.truncate(max.max(0.0) as usize);
        items
    }

    async fn find(&self, app: &App, query: &str) -> Loaded {
        let limit = app.setting("search.maxResults").as_f64().unwrap_or(10.0);
        let params =
            [("query", query.to_owned()), ("limit", js::number_to_string(limit)), ("type", String::from("tracks"))];
        let data = self.api(app, "/catalog/search", &params, None).await.unwrap_or_default();
        let tracks = build_all(records(js::at(&data, "tracks.items")))?;
        Ok(if tracks.is_empty() { empty() } else { json!({"loadType": "search", "data": tracks}) })
    }

    async fn recommend(&self, app: &App, id: &str) -> Loaded {
        let params = [("track_id", id.to_owned())];
        let Some(found) = self.api(app, "/track/get", &params, None).await else { return Ok(empty()) };
        let artist = js::at(&found, "performer.id");
        if !js::truthy(artist) || !artist.is_number() {
            return Ok(empty());
        }
        let number = track::number(js::parse_number(id));
        let body = json!({
            "limit": 20,
            "listened_tracks_ids": [number],
            "track_to_analyse": [{"track_id": number, "artist_id": artist}]
        });
        let data = self.api(app, "/dynamic/suggest", &[], Some(body)).await.unwrap_or_default();
        let tracks = build_all(records(js::at(&data, "tracks.items")))?;
        if tracks.is_empty() {
            return Ok(empty());
        }
        let data = json!({
            "info": {"name": "Qobuz Recommendations", "selectedTrack": 0},
            "pluginInfo": {"type": "recommendations"},
            "tracks": tracks
        });
        Ok(json!({"loadType": "playlist", "data": data}))
    }

    async fn one(&self, app: &App, id: &str) -> Loaded {
        let mut data = self.api(app, "/track/get", &[("track_id", id.to_owned())], None).await;
        if data.is_none() {
            let params = [("query", id.to_owned()), ("type", String::from("tracks")), ("limit", String::from("1"))];
            let found = self.api(app, "/catalog/search", &params, None).await.unwrap_or_default();
            let mut items = records(js::at(&found, "tracks.items"));
            data = items.find(|item| item.get("id").is_some_and(|held| js::to_text(held) == id)).cloned();
        }
        Ok(match data {
            Some(data) => json!({"loadType": "track", "data": build(&data)?}),
            None => empty(),
        })
    }

    async fn collection(&self, app: &App, kind: &str, id: &str) -> Loaded {
        let max = app.setting("playback.maxPlaylistLength").as_f64().unwrap_or(100.0);
        let first = js::number_to_string(max.min(50.0));
        let path = format!("/{kind}/get");
        let key = match kind {
            "album" => "album_id",
            "playlist" => "playlist_id",
            _ => "artist_id",
        };
        let mut params = vec![(key, id.to_owned())];
        if kind != "album" {
            params.push(("extra", String::from("tracks")));
        }
        let mut query = params.clone();
        query.push(("limit", first.clone()));
        let mut data = self.api(app, &path, &query, None).await;
        if data.is_none() && kind == "album" {
            let search = [("query", id.to_owned()), ("type", String::from("albums")), ("limit", String::from("1"))];
            let found = self.api(app, "/catalog/search", &search, None).await.unwrap_or_default();
            let number = js::parse_number(id);
            let album = records(js::at(&found, "albums.items")).find(|item| {
                item.get("id").is_some_and(|held| js::to_text(held) == id) || item["qobuz_id"].as_f64() == Some(number)
            });
            if let Some(album) = album {
                let query = [("album_id", js::to_text(&album["id"])), ("limit", first)];
                data = self.api(app, &path, &query, None).await;
            }
        }
        let Some(data) = data.filter(|data| data["tracks"].is_object()) else { return Ok(empty()) };
        if kind == "album" {
            params = vec![(key, js::to_text(&data["id"]))];
        }
        let mut items = self.all_tracks(app, &path, &params, &data["tracks"], max).await;
        let title = |key: &str, otherwise: &str| filled(&data[key]).unwrap_or(otherwise).to_owned();
        let name = match kind {
            "album" => {
                let album = json!({"title": data["title"], "image": data["image"], "id": data["id"]});
                items.iter_mut().for_each(|item| item["album"] = album.clone());
                title("title", "Unknown Album")
            }
            "playlist" => title("name", "Unknown Playlist"),
            _ => format!("{}'s Top Tracks", title("name", "Unknown Artist")),
        };
        Ok(playlist(name, build_all(&items)?))
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        let Some(found) = LINK.captures(url) else { return Ok(empty()) };
        let group = |index: usize| found.get(index).map(|group| group.as_str());
        let (Some(kind), Some(id)) = (group(1).or_else(|| group(3)), group(2).or_else(|| group(4))) else {
            return Ok(empty());
        };
        match kind {
            "track" => self.one(app, id).await,
            kind => self.collection(app, kind, id).await,
        }
    }

    async fn mirrored(&self, app: &App, track: &TrackInfo) -> Loaded {
        let query = format!("{} {}", track.title, track.author);
        let isrc = track.isrc.as_deref().filter(|isrc| !isrc.is_empty());
        let first = isrc.map_or_else(|| query.clone(), |isrc| format!("\"{isrc}\""));
        let mut found = app.sources.search_with_default(app, &first).await;
        if found_tracks(&found).is_empty() {
            found = app.sources.search_with_default(app, &query).await;
        }
        let listed: Vec<Value> = found_tracks(&found)
            .iter()
            .filter_map(|item| complete(&item["info"]))
            .map(|info| json!({"info": info}))
            .collect();
        if listed.is_empty() {
            return Ok(exception("No mirror found for this track.", "common"));
        }
        let options = matching::Options { allow_explicit: self.allow_explicit, ..matching::Options::default() };
        let Some(best) = matching::best(&listed, track, &options) else {
            return Ok(exception("No suitable match found.", "common"));
        };
        let same =
            |other: &&Value| ["title", "author", "length"].iter().all(|key| other["info"][*key] == best["info"][*key]);
        let chosen = listed.iter().find(same).unwrap_or(best);
        let stream = app.sources.track_url(app, &info_of(&chosen["info"]), Want::default(), false).await?;
        let mut result = Map::from_iter([(String::from("newTrack"), chosen.clone())]);
        if let Value::Object(stream) = stream {
            result.extend(stream);
        }
        Ok(result.into())
    }

    async fn stream(&self, app: &App, track: &TrackInfo) -> Loaded {
        let secret = self.keys().secret;
        if !self.token().is_empty() && !secret.is_empty() {
            let now = js::now_ms() / 1000;
            let format = &self.format;
            let signed =
                format!("trackgetFileUrlformat_id{format}intentstreamtrack_id{}{now}{secret}", track.identifier);
            let signature: String = Md5::digest(signed.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect();
            let params = [
                ("request_ts", now.to_string()),
                ("request_sig", signature),
                ("track_id", track.identifier.clone()),
                ("format_id", format.clone()),
                ("intent", String::from("stream")),
            ];
            let data = self.api(app, "/track/getFileUrl", &params, None).await.unwrap_or_default();
            let sample = &data["sample"];
            if let Some(url) = filled(&data["url"])
                && !(sample == true || sample == "true")
            {
                return Ok(json!({"url": url, "protocol": "https"}));
            }
            let sample = data.get("sample").map_or_else(|| String::from("undefined"), js::to_text);
            log!("debug", "Qobuz", "Direct stream not available (sample: {sample}), falling back to mirror.");
        }
        self.mirrored(app, track).await.or_else(|reason| {
            log!("error", "Qobuz", "Mirroring failed: {reason}");
            Ok(exception(&reason, "fault"))
        })
    }
}

impl Source for Qobuz {
    fn traits(&self) -> Traits {
        Traits {
            search_terms: &["qbsearch", "qbisrc", "qbrec"],
            patterns: vec![Regex::clone(&LINK)],
            priority: 90,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, app: &'a App) -> Task<'a, bool> {
        async move { self.prepare(app).await }.boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move {
            if term != "qbrec" {
                return self.find(app, query).await;
            }
            self.recommend(app, query).await.or_else(|reason| {
                log!("error", "Qobuz", "Error fetching recommendations: {reason}");
                Ok(json!({"loadType": "error", "exception": {"message": reason, "severity": "fault"}}))
            })
        }
        .boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move { self.load(app, url).await }.boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move { self.stream(app, track).await }.boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;

    #[test]
    fn the_secret_is_assembled_from_the_bundle() {
        let encoded = STANDARD.encode("top-secret-value") + &"x".repeat(44);
        let (seed, rest) = encoded.split_at(8);
        let (info, extras) = rest.split_at(20);
        let bundle = format!(
            "a):b.initialSeed(\"{seed}\",window.utimezone.bERLIN) timezones:[{{offset:1,name:\"Europe/Berlin\",info:\"{info}\",extras:\"{extras}\"}}]"
        );
        assert_eq!(app_secret(&bundle), Some(String::from("top-secret-value")));
    }
}
