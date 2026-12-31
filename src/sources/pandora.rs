use std::sync::RwLock;

use futures_util::FutureExt;
use http::Method;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures};
use serde_json::{Map, Value, json};

use super::{Loaded, Source, Task, Traits, Want, empty, exception, found_tracks, info_of, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::matching;
use crate::net::{Call, Payload, Reply};
use crate::track::{self, TrackInfo};

static LINK: Lazy<Regex> = lazy_regex!(r"^https?://(?:www\.)?pandora\.com/(?:playlist|station|podcast|artist)/.+");
const BASE: &str = "https://www.pandora.com";
const CDN: &str = "https://content-images.p-cdn.com/";
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const ARTIST_QUERY: &str = r#"query GetArtistDetailsWithCuratorsWeb($pandoraId: String!) {
      entity(id: $pandoraId) {
        ... on Artist {
          name
          topTracksWithCollaborations {
            ...TrackFragment
            __typename
          }
          __typename
        }
      }
    }
    fragment ArtFragment on Art {
      artId
      dominantColor
      artUrl: url(size: WIDTH_500)
    }
    fragment TrackFragment on Track {
      pandoraId: id
      type
      name
      duration
      shareableUrlPath: urlPath
      artistName: artist {
        name
        __typename
      }
      icon: art {
        ...ArtFragment
        __typename
      }
    }"#;

#[derive(Default, Clone)]
struct Tokens {
    auth: String,
    raw: String,
    csrf: String,
}

pub struct Pandora {
    csrf: Option<String>,
    remote: Option<String>,
    tokens: RwLock<Tokens>,
}

fn filled(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

fn present<'a>(values: impl IntoIterator<Item = &'a Value>) -> &'a Value {
    values.into_iter().find(|value| !value.is_null()).unwrap_or(&Value::Null)
}

fn build(item: &Value) -> Result<Value, String> {
    let absolute = |prefix: &str, path: &str| {
        if path.starts_with("http") { path.to_owned() } else { format!("{prefix}{path}") }
    };
    let artwork = filled(js::at(item, "icon.artUrl")).map(|url| absolute(CDN, url));
    let path = present([&item["shareableUrlPath"], &item["urlPath"]]);
    let uri = filled(path).map(|path| absolute(BASE, path)).unwrap_or_default();
    let duration = present([&item["duration"], &item["trackLength"], &item["length"]]);
    let name = &item["artistName"];
    let name = if name.is_object() { &name["name"] } else { name };
    let author = present([name, &item["programName"]]);
    let identifier = present([&item["pandoraId"], &item["id"]]);
    let or = |value: &Value, otherwise: &str| {
        if value.is_null() { Value::from(otherwise) } else { value.clone() }
    };
    let info = json!({
        "identifier": or(identifier, "unknown"),
        "isSeekable": true,
        "author": or(author, "Unknown Artist"),
        "length": track::number(duration.as_f64().unwrap_or_default() * 1000.0),
        "isStream": false,
        "position": 0,
        "title": or(&item["name"], "Unknown Title"),
        "uri": uri,
        "artworkUrl": artwork,
        "isrc": item["isrc"],
        "sourceName": "pandora"
    });
    track_of(info, json!({}))
}

fn values(map: &Value) -> impl Iterator<Item = (&String, &Value)> {
    map.as_object().into_iter().flatten()
}

fn build_all<'a>(items: impl IntoIterator<Item = &'a Value>) -> Result<Vec<Value>, String> {
    items.into_iter().map(build).collect()
}

fn listing(kind: &str, name: Value, tracks: Vec<Value>) -> Value {
    let data = json!({"info": {"name": name, "selectedTrack": 0}, "tracks": tracks, "pluginInfo": {}});
    json!({"loadType": kind, "data": data})
}

fn named(value: &Value, otherwise: &str) -> Value {
    if value.is_null() { otherwise.into() } else { value.clone() }
}

fn refused(error: Option<&str>, message: &Value) -> Value {
    let message = error.map(str::to_owned).or_else(|| (!message.is_null()).then(|| js::to_text(message)));
    let message = message.unwrap_or_else(|| String::from("Unknown error"));
    json!({"loadType": "error", "exception": {"message": message, "severity": "common"}})
}

fn body_of(reply: &Reply) -> Value {
    match reply.body.as_str() {
        Some(text) => serde_json::from_str(text).unwrap_or_default(),
        None => reply.body.clone(),
    }
}

impl Pandora {
    pub fn new(config: &Value) -> Self {
        Self {
            csrf: filled(&config["csrfToken"]).map(str::to_owned),
            remote: filled(&config["remoteTokenUrl"]).map(str::to_owned),
            tokens: RwLock::default(),
        }
    }

    fn tokens(&self) -> Tokens {
        self.tokens.read().map(|tokens| tokens.clone()).unwrap_or_default()
    }

    fn keep(&self, app: &App, tokens: Tokens, lifetime: Option<i64>) {
        if let Some(lifetime) = lifetime {
            app.credentials.set("pandora_auth_token", tokens.auth.clone().into(), lifetime);
            let csrf = json!({"raw": tokens.raw, "parsed": tokens.csrf});
            app.credentials.set("pandora_csrf_token", csrf, lifetime);
        }
        if let Ok(mut held) = self.tokens.write() {
            *held = tokens;
        }
    }

    fn assumed(csrf: &str) -> String {
        format!("csrftoken={csrf};Path=/;Domain=.pandora.com;Secure")
    }

    async fn remote_tokens(&self, app: &App, url: &str) -> bool {
        log!("info", "Pandora", "Fetching tokens from remote provider: {url}");
        let reply = match app.net.request(&Call::get(url)).await {
            Ok(reply) => reply,
            Err(reason) => {
                log!("warn", "Pandora", "Exception during remote token fetch: {reason}. Falling back to local login.");
                return false;
            }
        };
        let body = &reply.body;
        let (auth, csrf) = (filled(&body["authToken"]), filled(&body["csrfToken"]));
        if let (Some(auth), Some(csrf)) = (auth, csrf)
            && !reply.failed()
            && js::truthy(&body["success"])
        {
            let lifetime = body["expires_in_seconds"].as_f64().unwrap_or(3600.0) * 1000.0;
            let tokens = Tokens { auth: auth.to_owned(), raw: Self::assumed(csrf), csrf: csrf.to_owned() };
            self.keep(app, tokens, Some(lifetime as i64));
            log!("info", "Pandora", "Successfully initialized with remote tokens (bypass active).");
            return true;
        }
        log!("warn", "Pandora", "Remote provider failed (Status: {}). Falling back to local login.", reply.status);
        false
    }

    async fn front_csrf(&self, app: &App) -> Result<Option<(String, String)>, String> {
        if let Some(csrf) = &self.csrf {
            return Ok(Some((Self::assumed(csrf), csrf.clone())));
        }
        let reply = app.net.request(&Call::new(Method::HEAD, BASE)).await?;
        if reply.error.is_some() {
            return Ok(None);
        }
        let cookie = reply
            .headers
            .get_all("set-cookie")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .find(|cookie| cookie.starts_with("csrftoken="));
        Ok(cookie.and_then(|cookie| {
            let (_, parsed) = regex_captures!("csrftoken=([a-f0-9]{16})", cookie)?;
            Some((cookie.split(';').next().unwrap_or_default().to_owned(), parsed.to_owned()))
        }))
    }

    async fn login(&self, app: &App) -> Result<bool, String> {
        let Some((raw, csrf)) = self.front_csrf(app).await? else { return Ok(false) };
        let call = Call::new(Method::POST, format!("{BASE}/api/v1/auth/anonymousLogin"))
            .header("Cookie", raw.as_str())
            .header("Content-Type", "application/json")
            .header("Accept", "*/*")
            .header("X-CsrfToken", csrf.as_str());
        let reply = app.net.request(&call).await?;
        if reply.error.is_some() || reply.body["errorCode"] == 0 {
            return Ok(false);
        }
        let Some(auth) = reply.body["authToken"].as_str() else { return Ok(false) };
        self.keep(app, Tokens { auth: auth.to_owned(), raw, csrf }, Some(DAY_MS));
        Ok(true)
    }

    async fn prepare(&self, app: &App) -> bool {
        let auth = app.credentials.get("pandora_auth_token");
        let csrf = app.credentials.get("pandora_csrf_token");
        if let (Some(auth), Some(csrf)) = (auth.as_ref().and_then(filled), csrf.filter(js::truthy)) {
            let text = |key: &str| csrf[key].as_str().unwrap_or_default().to_owned();
            let tokens = Tokens { auth: auth.to_owned(), raw: text("raw"), csrf: text("parsed") };
            self.keep(app, tokens, None);
            log!("info", "Pandora", "Loaded Pandora credentials from CredentialManager.");
            return true;
        }
        if let Some(url) = &self.remote
            && self.remote_tokens(app, url).await
        {
            return true;
        }
        self.login(app).await.unwrap_or_else(|reason| {
            log!("error", "Pandora", "Failed to initialize: {reason}");
            false
        })
    }

    fn signed(&self, path: &str, body: &Value) -> Call {
        let tokens = self.tokens();
        let mut call = Call::new(Method::POST, format!("{BASE}{path}"))
            .header("Cookie", tokens.raw)
            .header("X-CsrfToken", tokens.csrf)
            .header("X-AuthToken", tokens.auth)
            .header("Content-Type", "application/json")
            .plain()
            .http1();
        call.payload = Payload::Text(js::stringify(body));
        call
    }

    async fn post(&self, app: &App, path: &str, body: Value) -> Result<(Option<String>, Value), String> {
        let reply = app.net.request(&self.signed(path, &body)).await?;
        let body = body_of(&reply);
        Ok((reply.error, body))
    }

    fn limit(app: &App) -> usize {
        app.setting("playback.maxPlaylistLength").as_u64().unwrap_or(100) as usize
    }

    async fn find(&self, app: &App, query: &str) -> Loaded {
        let limit = app.setting("search.maxResults");
        let body = json!({
            "query": query,
            "types": ["TR"],
            "listener": null,
            "start": 0,
            "count": if limit.is_null() { json!(10) } else { limit.clone() },
            "annotate": true,
            "searchTime": 0,
            "annotationRecipe": "CLASS_OF_2019"
        });
        let call = Call::post(format!("{BASE}/api/v3/sod/search"), body)
            .header("Content-Type", "application/json")
            .header("Accept", "*/*")
            .plain();
        let reply = app.net.request(&call).await?;
        if let Some(reason) = &reply.error {
            return Ok(refused(Some(reason), &Value::Null));
        }
        if reply.body["results"].as_array().is_none_or(Vec::is_empty) {
            return Ok(empty());
        }
        let annotated = values(&reply.body["annotations"]).map(|(_, item)| item);
        let tracks = build_all(annotated.filter(|item| item["type"] == "TR"))?;
        Ok(json!({"loadType": "search", "data": tracks}))
    }

    async fn artist(&self, app: &App, id: &str) -> Loaded {
        let (error, data) =
            self.post(app, "/api/v4/catalog/annotateObjectsSimple", json!({"pandoraIds": [id]})).await?;
        if error.is_some() || data["message"].is_string() {
            return Ok(refused(error.as_deref(), &data["message"]));
        }
        let Some((_, item)) = values(&data).next().filter(|(key, item)| !key.is_empty() && js::truthy(item)) else {
            return Ok(empty());
        };
        let pandora_id = filled(&item["pandoraId"]);
        Ok(match (item["type"].as_str(), pandora_id) {
            (Some("TR"), _) => json!({"loadType": "track", "data": build(item)?}),
            (Some("AL"), Some(id)) => {
                return self.album(app, id, named(&item["name"], "Unknown Album")).await;
            }
            (Some("AR"), Some(id)) => return self.top_tracks(app, id).await,
            _ => empty(),
        })
    }

    async fn album(&self, app: &App, id: &str, name: Value) -> Loaded {
        let (error, data) = self.post(app, "/api/v4/catalog/getDetails", json!({"pandoraId": id})).await?;
        if error.is_some() || js::truthy(&data["errors"]) {
            return Ok(refused(error.as_deref(), &"Unknown album error".into()));
        }
        let listed = values(&data["annotations"]).map(|(_, item)| item).take(Self::limit(app));
        Ok(listing("album", name, build_all(listed)?))
    }

    async fn top_tracks(&self, app: &App, id: &str) -> Loaded {
        let body = json!({
            "operationName": "GetArtistDetailsWithCuratorsWeb",
            "query": ARTIST_QUERY,
            "variables": {"pandoraId": id}
        });
        let (error, data) = self.post(app, "/api/v1/graphql/graphql", body).await?;
        if error.is_some() || js::truthy(&data["errors"]) {
            return Ok(refused(error.as_deref(), &"Unknown artist error".into()));
        }
        let top = js::at(&data, "data.entity.topTracksWithCollaborations").as_array();
        let mut tracks = Vec::new();
        for item in top.into_iter().flatten().take(Self::limit(app)) {
            let mut picked = Map::new();
            for key in ["name", "artistName", "shareableUrlPath", "icon", "pandoraId", "duration"] {
                if let Some(value) = item.get(key) {
                    picked.insert(key.to_owned(), value.clone());
                }
            }
            tracks.push(build(&picked.into())?);
        }
        let name = named(js::at(&data, "data.entity.name"), "Unknown Artist");
        Ok(listing("artist", format!("{}'s Top Tracks", js::to_text(&name)).into(), tracks))
    }

    async fn playlist(&self, app: &App, id: &str) -> Loaded {
        let limit = Self::limit(app);
        let body = json!({"request": {
            "pandoraId": id,
            "playlistVersion": 0,
            "offset": 0,
            "limit": limit,
            "annotationLimit": limit,
            "allowedTypes": ["TR", "AM"],
            "bypassPrivacyRules": true
        }});
        let tokens = self.tokens();
        let call = Call::post(format!("{BASE}/api/v7/playlists/getTracks"), body)
            .header("Cookie", tokens.raw)
            .header("X-CsrfToken", tokens.csrf)
            .header("X-AuthToken", tokens.auth)
            .header("Content-Type", "application/json")
            .plain();
        let reply = app.net.request(&call).await?;
        if let Some(reason) = &reply.error {
            return Ok(refused(Some(reason), &Value::Null));
        }
        let chosen = values(&reply.body["annotations"]).filter(|(key, _)| key.contains("TR:"));
        let tracks = build_all(chosen.map(|(_, item)| item))?;
        Ok(listing("playlist", named(&reply.body["name"], "Playlist"), tracks))
    }

    async fn station_tracks(&self, app: &App, id: &str, station: &Value) -> Result<Vec<Value>, String> {
        let mut tracks = Vec::new();
        match self.post(app, "/api/v1/playlist/getPlaylist", json!({"stationId": id})).await {
            Ok((_, data)) => {
                for item in data["items"].as_array().into_iter().flatten() {
                    if !js::truthy(&item["songName"]) {
                        continue;
                    }
                    tracks.push(build(&json!({
                        "name": item["songName"],
                        "artistName": item["artistName"],
                        "shareableUrlPath": item["songDetailUrl"],
                        "icon": {"artUrl": item["albumArtUrl"]},
                        "pandoraId": item["songId"],
                        "duration": item["trackLength"]
                    }))?);
                }
            }
            Err(reason) => log!("warn", "Pandora", "Failed to fetch station playlist: {reason}"),
        }
        if tracks.is_empty() {
            for seed in station["seeds"].as_array().into_iter().flatten().take(Self::limit(app)) {
                let song = &seed["song"];
                if !js::truthy(song) {
                    continue;
                }
                let art = seed["art"].as_array().and_then(|art| art.last()).map(|art| &art["url"]);
                tracks.push(build(&json!({
                    "name": song["songTitle"],
                    "artistName": song["artistSummary"],
                    "shareableUrlPath": song["songDetailUrl"],
                    "icon": {"artUrl": art},
                    "pandoraId": song["songId"]
                }))?);
            }
        }
        Ok(tracks)
    }

    async fn station(&self, app: &App, id: &str) -> Loaded {
        let (error, data) = self.post(app, "/api/v1/station/getStationDetails", json!({"stationId": id})).await?;
        if error.is_some() || js::truthy(&data["message"]) {
            return Ok(refused(error.as_deref(), &data["message"]));
        }
        let tracks = self.station_tracks(app, id, &data).await?;
        Ok(listing("station", named(&data["name"], "Station"), tracks))
    }

    async fn episodes(&self, app: &App, id: &str) -> Loaded {
        let request = json!({"catalogVersion": 4, "pandoraId": id});
        let (error, data) = self.post(app, "/api/v1/aesop/getAllEpisodesByPodcastProgram", request).await?;
        if error.is_some() || js::truthy(&data["message"]) {
            return Ok(refused(error.as_deref(), &data["message"]));
        }
        let labelled = js::at(&data, "episodes.episodesWithLabel").as_array();
        let ids: Vec<&Value> = labelled
            .into_iter()
            .flatten()
            .filter_map(|year| year["episodes"].as_array())
            .flatten()
            .take(Self::limit(app))
            .collect();
        let request = json!({"catalogVersion": 4, "pandoraIds": ids});
        let (error, data) = self.post(app, "/api/v1/aesop/annotateObjects", request).await?;
        if error.is_some() || js::truthy(&data["message"]) {
            return Ok(refused(error.as_deref(), &data["message"]));
        }
        let annotations = &data["annotations"];
        let tracks = build_all(values(annotations).map(|(_, item)| item))?;
        let program = values(annotations).find(|(_, item)| item["type"] == "PC");
        let name = program.map_or_else(|| "Podcast".into(), |(_, item)| named(&item["name"], "Podcast"));
        Ok(listing("podcast", name, tracks))
    }

    async fn podcast(&self, app: &App, id: &str) -> Loaded {
        let request = json!({"catalogVersion": 4, "pandoraId": id});
        let (error, data) = self.post(app, "/api/v1/aesop/getDetails", request).await?;
        if error.is_some() || js::truthy(&data["message"]) {
            return Ok(refused(error.as_deref(), &data["message"]));
        }
        let details = &data["details"];
        let kind = present([&details["podcastProgramDetails"]["type"], &details["podcastEpisodeDetails"]["type"]]);
        if kind == "PE"
            && let Some(episode) = filled(&details["podcastEpisodeDetails"]["pandoraId"])
            && js::truthy(&details["annotations"][episode])
        {
            return Ok(json!({"loadType": "track", "data": build(&details["annotations"][episode])?}));
        }
        if kind == "PC" {
            return self.episodes(app, id).await;
        }
        Ok(empty())
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        let found = regex_captures!(r"^https://www\.pandora\.com/(playlist|station|podcast|artist)/.+", url);
        let Some((_, kind)) = found else { return Ok(empty()) };
        let id = url.split('/').next_back().unwrap_or_default();
        match kind {
            "artist" => self.artist(app, id).await,
            "playlist" => self.playlist(app, id).await,
            "station" => self.station(app, id).await,
            _ => self.podcast(app, id).await,
        }
    }

    async fn stream(&self, app: &App, track: &TrackInfo) -> Loaded {
        let query = format!("{} {}", track.title, track.author);
        let isrc = track.isrc.as_deref().filter(|isrc| !isrc.is_empty());
        let first = isrc.map_or_else(|| query.clone(), |isrc| format!("\"{isrc}\""));
        let mut found = app.sources.search_with_default(app, &first).await;
        if found_tracks(&found).is_empty() {
            found = app.sources.search_with_default(app, &query).await;
        }
        let tracks = found_tracks(&found);
        if tracks.is_empty() {
            return Ok(exception("No matching track found on default source.", "common"));
        }
        let Some(best) = matching::best(tracks, track, &matching::Options::default()) else {
            return Ok(exception("No suitable alternative found after filtering.", "common"));
        };
        let stream = app.sources.track_url(app, &info_of(&best["info"]), Want::default(), false).await?;
        let mut result = Map::from_iter([(String::from("newTrack"), best.clone())]);
        if let Value::Object(stream) = stream {
            result.extend(stream);
        }
        Ok(result.into())
    }
}

impl Source for Pandora {
    fn traits(&self) -> Traits {
        Traits { search_terms: &["pdsearch"], patterns: vec![Regex::clone(&LINK)], priority: 80, ..Traits::default() }
    }

    fn setup<'a>(&'a self, app: &'a App) -> Task<'a, bool> {
        async move { self.prepare(app).await }.boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move { self.find(app, query).await }.boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move { self.load(app, url).await }.boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move { self.stream(app, track).await.or_else(|reason| Ok(exception(&reason, "fault"))) }.boxed()
    }
}
