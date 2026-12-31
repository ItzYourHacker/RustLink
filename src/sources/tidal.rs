use std::sync::RwLock;

use futures_util::FutureExt;
use futures_util::future::join_all;
use lazy_regex::{Regex, regex, regex_captures, regex_is_match};
use serde_json::{Map, Value, json};
use url::Url;

use super::{Audio, Loaded, Lost, Source, Task, Traits, Want, empty, exception, failure, found_tracks, isrc_search};
use super::{find_copy, play_copy, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::matching::Options;
use crate::net::{Call, parse_json};
use crate::streams::{self, StreamRequest};
use crate::track::{TrackInfo, base64_bytes, number};

const API: &str = "https://api.tidal.com/v1/";
const ASSET: &str = "https://tidal.com/assets/index-CJ0DsMmf.js";
const AGENT: &str = "TIDAL/3704 CFNetwork/1220.1 Darwin/20.3.0";
const TOKEN_LIFETIME_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const QUALITIES: &[&str] = &["HI_RES_LOSSLESS", "LOSSLESS", "HIGH", "LOW"];
const PAGE: usize = 50;
const INFO_FIELDS: &[&str] = &[
    "identifier",
    "isSeekable",
    "author",
    "length",
    "isStream",
    "position",
    "title",
    "uri",
    "artworkUrl",
    "isrc",
    "sourceName",
];

pub struct Tidal {
    token: RwLock<Option<String>>,
    country: String,
    page_limit: usize,
    page_batch: usize,
    hifi_apis: Vec<String>,
    hifi_qualities: Vec<String>,
}

fn strings(value: &Value) -> Vec<String> {
    value.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
}

fn records(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten().filter(|item| item.is_object())
}

fn text<'a>(value: &'a Value, name: &str) -> Option<&'a str> {
    js::at(value, name).as_str().filter(|text| !text.is_empty())
}

fn track(item: &Value) -> Result<Option<Value>, String> {
    let id = js::at(item, "id");
    if id.is_null() {
        return Ok(None);
    }
    let id = js::to_text(id);
    let artists: Vec<&str> = records(js::at(item, "artists")).filter_map(|artist| text(artist, "name")).collect();
    let artists = artists.join(", ");
    let cover = text(item, "album.cover")
        .map(|cover| format!("https://resources.tidal.com/images/{}/1280x1280.jpg", cover.replace('-', "/")));
    let info = json!({
        "identifier": id,
        "isSeekable": true,
        "author": if artists.is_empty() { "Unknown Artist" } else { &artists },
        "length": number(js::at(item, "duration").as_f64().unwrap_or_default() * 1000.0),
        "isStream": false,
        "position": 0,
        "title": text(item, "title").unwrap_or("Unknown Title"),
        "uri": text(item, "url").map_or_else(|| format!("https://tidal.com/browse/track/{id}"), str::to_owned),
        "artworkUrl": cover,
        "isrc": text(item, "isrc"),
        "sourceName": "tidal"
    });
    track_of(info, json!({})).map(Some)
}

fn built<'a>(items: impl Iterator<Item = &'a Value>) -> Result<Vec<Value>, String> {
    items.filter_map(|item| track(item).transpose()).collect()
}

fn inner(item: &Value) -> &Value {
    Some(js::at(item, "item")).filter(|nested| nested.is_object()).unwrap_or(item)
}

fn playlist(name: &str, tracks: Vec<Value>) -> Value {
    json!({
        "loadType": "playlist",
        "data": {"info": {"name": name, "selectedTrack": 0}, "tracks": tracks, "pluginInfo": {}}
    })
}

fn caught(result: Loaded) -> Value {
    result.unwrap_or_else(|reason| failure(&reason, "fault", None))
}

fn reordered(info: &Value) -> Value {
    INFO_FIELDS
        .iter()
        .map(|name| {
            ((*name).to_owned(), Some(js::at(info, name)).filter(|value| *value != "").cloned().unwrap_or_default())
        })
        .collect::<Map<_, _>>()
        .into()
}

impl Tidal {
    pub fn new(config: &Value) -> Self {
        let count = |name: &str, fallback: f64| js::at(config, name).as_f64().unwrap_or(fallback).max(0.0) as usize;
        let qualities = strings(js::at(config, "hifiQualities"));
        Self {
            token: RwLock::new(js::at(config, "token").as_str().map(str::to_owned)),
            country: text(config, "countryCode").unwrap_or("US").to_owned(),
            page_limit: count("playlistLoadLimit", 2.0),
            page_batch: count("playlistPageLoadConcurrency", 5.0).max(1),
            hifi_apis: strings(js::at(config, "hifiApis"))
                .into_iter()
                .map(|url| url.strip_suffix('/').map_or_else(|| url.clone(), str::to_owned))
                .collect(),
            hifi_qualities: if qualities.is_empty() {
                QUALITIES.iter().map(|name| (*name).to_owned()).collect()
            } else {
                qualities
            },
        }
    }

    fn token(&self) -> String {
        self.token.read().ok().and_then(|token| token.clone()).unwrap_or_default()
    }

    fn keep(&self, token: &str) {
        if let Ok(mut current) = self.token.write() {
            *current = Some(token.to_owned());
        }
    }

    async fn json(&self, app: &App, endpoint: &str, params: &[(&str, String)]) -> Loaded {
        let mut url = Url::parse(&format!("{API}{endpoint}")).map_err(|_| String::from("Invalid URL"))?;
        let params = params.iter().map(|(name, value)| (*name, value.as_str()));
        url.query_pairs_mut().extend_pairs(params).append_pair("countryCode", &self.country);
        let call = Call::get(url).header("x-tidal-token", self.token()).header("User-Agent", AGENT).http1();
        let reply = app.net.request(&call).await?;
        if reply.status != 200 {
            return Err(format!("Failed to fetch from Tidal API: Status {}", reply.status));
        }
        let body = if reply.body.is_string() { parse_json(reply.text()).unwrap_or_default() } else { reply.body };
        Ok(Some(body).filter(Value::is_object).unwrap_or_default())
    }

    async fn find(&self, app: &App, query: &str) -> Loaded {
        let limit = js::number_to_string(app.setting("search.maxResults").as_f64().unwrap_or(10.0));
        let params = [("query", query.to_owned()), ("limit", limit), ("types", String::from("TRACKS"))];
        let data = self.json(app, "search", &params).await?;
        let items = js::at(&data, "tracks.items");
        if records(items).next().is_none() {
            return Ok(empty());
        }
        Ok(json!({"loadType": "search", "data": built(records(items))?}))
    }

    async fn recommend(&self, app: &App, query: &str) -> Loaded {
        let mut id = query.to_owned();
        if !regex_is_match!("^[0-9]+$", query) {
            let result = caught(self.find(app, query).await);
            match found_tracks(&result).first() {
                Some(track) => id = js::to_text(js::at(track, "info.identifier")),
                None => return Ok(empty()),
            }
        }
        let data = self.json(app, &format!("tracks/{id}"), &[]).await?;
        match text(&data, "mixes.TRACK_MIX") {
            Some(mix) => Ok(caught(self.mix(app, mix).await)),
            None => Ok(empty()),
        }
    }

    async fn mix(&self, app: &App, id: &str) -> Loaded {
        let data = self.json(app, &format!("mixes/{id}/items"), &[("limit", String::from("100"))]).await?;
        let items = js::at(&data, "items");
        if records(items).next().is_none() {
            return Ok(empty());
        }
        Ok(json!({
            "loadType": "playlist",
            "data": {
                "info": {"name": format!("Mix: {id}"), "selectedTrack": 0},
                "pluginInfo": {"type": "recommendations"},
                "tracks": built(records(items).map(inner))?
            }
        }))
    }

    async fn song(&self, app: &App, id: &str) -> Loaded {
        let data = self.json(app, &format!("tracks/{id}"), &[]).await?;
        Ok(match track(&data)? {
            Some(track) => json!({"loadType": "track", "data": track}),
            None => empty(),
        })
    }

    async fn album(&self, app: &App, id: &str) -> Loaded {
        let (about, list) = (format!("albums/{id}"), format!("albums/{id}/tracks"));
        let limit = [("limit", String::from("100"))];
        let (album, songs) = tokio::join!(self.json(app, &about, &[]), self.json(app, &list, &limit));
        let (album, songs) = (album?, songs?);
        let items = js::at(&songs, "items");
        if album.is_null() || records(items).next().is_none() {
            return Ok(empty());
        }
        Ok(playlist(text(&album, "title").unwrap_or("Unknown Album"), built(records(items))?))
    }

    async fn playlist(&self, app: &App, id: &str) -> Loaded {
        let (about, list) = (format!("playlists/{id}"), format!("playlists/{id}/tracks"));
        let page = |index: usize| {
            let list = &list;
            async move { self.json(app, list, &[("limit", PAGE.to_string()), ("offset", (index * PAGE).to_string())]).await }
        };
        let (data, first) = tokio::join!(self.json(app, &about, &[]), page(0));
        let data = data?;
        let total = js::at(&data, "numberOfTracks").as_f64().unwrap_or_default();
        if total == 0.0 {
            return Ok(empty());
        }
        let first = first?;
        let mut items: Vec<Value> = records(js::at(&first, "items")).cloned().collect();
        if items.is_empty() {
            return Ok(empty());
        }
        let mut pages = (total / PAGE as f64).ceil() as usize;
        if self.page_limit > 0 {
            pages = pages.min(self.page_limit);
        }
        for batch in join_all((1..pages).map(page)).await.chunks(self.page_batch) {
            match batch.iter().find_map(|page| page.as_ref().err()) {
                Some(reason) => log!("warn", "Tidal", "Failed to fetch a batch of playlist pages: {reason}"),
                None => items.extend(batch.iter().flatten().flat_map(|page| records(js::at(page, "items"))).cloned()),
            }
        }
        let tracks = built(items.iter().map(inner))?;
        let name = text(&data, "title").unwrap_or("Unknown Playlist");
        let total = js::number_to_string(total);
        log!("info", "Tidal", "Loaded {} of {total} tracks from playlist \"{name}\".", tracks.len());
        Ok(playlist(name, tracks))
    }

    async fn artist(&self, app: &App, id: &str) -> Loaded {
        let Some(base) = self.hifi_apis.first() else {
            log!("warn", "Tidal", "No hifi APIs configured, cannot load artist {id}");
            return Ok(empty());
        };
        log!("debug", "Tidal", "Fetching artist data via hifi for: {id}");
        let about = Call::get(format!("{base}/artist/?id={id}")).http1();
        let songs = Call::get(format!("{base}/artist/?f={id}&skip_tracks=true")).http1();
        let (about, songs) = tokio::try_join!(app.net.request(&about), app.net.request(&songs))?;
        let items = js::at(&songs.body, "tracks");
        if songs.status != 200 || records(items).next().is_none() {
            log!("warn", "Tidal", "hifi artist tracks fetch failed for {id}: {}", songs.status);
            return Ok(empty());
        }
        let name = text(&about.body, "artist.name").map_or_else(|| format!("Artist {id}"), str::to_owned);
        let tracks = built(records(items))?;
        log!("debug", "Tidal", "Loaded {} tracks for artist \"{name}\"", tracks.len());
        Ok(playlist(&name, tracks))
    }

    async fn hifi(&self, app: &App, id: &str) -> Option<Value> {
        if self.hifi_apis.is_empty() {
            log!("warn", "Tidal", "No hifi APIs configured, skipping direct stream");
            return None;
        }
        for base in &self.hifi_apis {
            for quality in &self.hifi_qualities {
                let url = format!("{base}/track/?id={id}&quality={quality}");
                log!("debug", "Tidal", "Trying hifi: {url}");
                match hifi_stream(app, url).await {
                    Ok((stream, codecs)) => {
                        let format = js::to_text(js::at(&stream, "format"));
                        log!(
                            "debug",
                            "Tidal",
                            "  ✓ Direct stream: quality={quality} format={format} codec={codecs} api={base}"
                        );
                        return Some(stream);
                    }
                    Err(reason) => log!("debug", "Tidal", "  ✗ {quality} @ {base} → {reason}"),
                }
            }
        }
        log!("warn", "Tidal", "All hifi APIs exhausted for track {id}, will mirror");
        None
    }
}

async fn hifi_stream(app: &App, url: String) -> Result<(Value, String), String> {
    let reply = app.net.request(&Call::get(url).http1()).await?;
    if reply.status != 200 || !js::truthy(&reply.body) {
        return Err(reply.status.to_string());
    }
    let manifest = text(&reply.body, "data.manifest").ok_or("no manifest field")?;
    let manifest = parse_json(&String::from_utf8_lossy(&base64_bytes(manifest)))?;
    let urls = strings(js::at(&manifest, "urls"));
    let url = urls.first().filter(|url| !url.is_empty()).ok_or("no URL in manifest")?;
    let format = if text(&manifest, "mimeType").is_some_and(|kind| kind.contains("flac")) { "flac" } else { "mp4" };
    let codecs = js::at(&manifest, "codecs").as_str().unwrap_or("unknown").to_owned();
    Ok((json!({"url": url, "protocol": "https", "format": format}), codecs))
}

fn pattern() -> &'static Regex {
    regex!(
        r"^https?://(?:(?:listen|www)\.)?tidal\.com/(?:browse/)?(album|track|playlist|mix|artist)/([a-zA-Z0-9-]+)(?:/[a-zA-Z0-9/_-]*)?(?:\?.*)?$"
    )
}

impl Source for Tidal {
    fn traits(&self) -> Traits {
        Traits {
            search_terms: &["tdsearch", "tdrec"],
            patterns: vec![pattern().clone()],
            priority: 90,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, app: &'a App) -> Task<'a, bool> {
        async move {
            let token = self.token();
            if !token.is_empty() && token != "token_here" {
                return true;
            }
            if let Some(token) =
                app.credentials.get("tidal_token").as_ref().and_then(Value::as_str).filter(|token| !token.is_empty())
            {
                self.keep(token);
                log!("info", "Tidal", "Loaded valid token from CredentialManager.");
                return true;
            }
            match app.net.request(&Call::get(ASSET)).await {
                Ok(reply) if reply.error.is_none() && (200..300).contains(&reply.status) => {
                    let ids = regex!(r#"clientId\s*[:=]\s*"([^"]+)""#);
                    match ids.captures_iter(reply.text()).nth(1) {
                        Some(found) => {
                            self.keep(&found[1]);
                            log!("info", "Tidal", "Fetched new token.");
                            app.credentials.set("tidal_token", found[1].into(), TOKEN_LIFETIME_MS);
                        }
                        None => log!("warn", "Tidal", "No clientId found in remote asset"),
                    }
                }
                Ok(reply) if reply.error.is_none() => {
                    log!("warn", "Tidal", "Token fetch failed: Status {}", reply.status);
                }
                _ => log!("warn", "Tidal", "Token fetch failed: fetch failed"),
            }
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move {
            Ok(caught(if term == "tdrec" { self.recommend(app, query).await } else { self.find(app, query).await }))
        }
        .boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            let Some(found) = pattern().captures(url) else { return Ok(empty()) };
            if let Some((_, id)) = regex_captures!("/album/[a-zA-Z0-9-]+/track/([a-zA-Z0-9-]+)", url) {
                return self.song(app, id).await;
            }
            let id = &found[2];
            match &found[1] {
                "track" => self.song(app, id).await,
                "album" => self.album(app, id).await,
                "mix" => Ok(caught(self.mix(app, id).await)),
                "playlist" => self.playlist(app, id).await,
                _ => self.artist(app, id).await,
            }
        }
        .boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let refusal = |status| (!matches!(status, 200 | 206)).then(|| format!("Status {status}"));
            streams::fetch(app, Call::get(request.url), refusal).await
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, want: Want) -> Task<'a, Loaded> {
        async move {
            log!("debug", "Tidal", "Attempting direct hifi for: {} [{}]", track.title, track.identifier);
            if let Some(stream) = self.hifi(app, &track.identifier).await {
                return Ok(stream);
            }
            log!("debug", "Tidal", "Falling back to default search mirror for: {}", track.title);
            let query = format!("{} {}", track.title, track.author);
            let attempt = async {
                let searches = [isrc_search(track, &query), query.clone()];
                let copy = find_copy(app, track, &searches, &Options::default()).await?;
                let info = reordered(js::at(&copy, "info"));
                play_copy(app, &copy, json!({"info": info}), want).await.map_err(Lost::Failed)
            };
            Ok(match attempt.await {
                Ok(stream) => stream,
                Err(Lost::Nothing) => exception("No matching track found on default source.", "common"),
                Err(Lost::Unsuitable) => exception("No suitable alternative found after filtering.", "common"),
                Err(Lost::Failed(reason)) => {
                    log!("error", "Tidal", "getTrackUrl failed for \"{}\": {reason}", track.title);
                    exception(&reason, "fault")
                }
            })
        }
        .boxed()
    }
}
