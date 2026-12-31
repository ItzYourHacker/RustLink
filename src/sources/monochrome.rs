use std::sync::Mutex;
use std::time::Duration;

use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures};
use rand::Rng;
use serde_json::{Map, Value, json};
use url::form_urlencoded::Serializer;

use super::{Audio, Loaded, Source, Task, Traits, Want, empty, exception, lenient_base64, track_of};
use crate::app::App;
use crate::dash;
use crate::hls::{self, Hls};
use crate::js;
use crate::log;
use crate::net::Call;
use crate::streams::{self, AudioStream, StreamRequest};
use crate::track::{self, TrackInfo};

static SITE: Lazy<Regex> = lazy_regex!(r"^https?://monochrome\.tf/(track|album|playlist|artist|video)/[A-Za-z0-9_-]+");
static TIDAL: Lazy<Regex> =
    lazy_regex!(r"^https?://(?:www\.)?tidal\.com/(?:browse/)?(track|album|playlist|artist|video)/[A-Za-z0-9_-]+");
const STREAM_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
const INSTANCES: &[&str] = &[
    "https://tidal-api.binimum.org",
    "https://eu-central.monochrome.tf",
    "https://us-west.monochrome.tf",
    "https://triton.squid.wtf",
    "https://hifi.geeked.wtf",
    "https://wolf.qqdl.site",
    "https://vogel.qqdl.site",
    "https://katze.qqdl.site",
    "https://hund.qqdl.site",
    "https://api.monochrome.tf",
];
const QOBUZ: &[&str] = &["https://qobuz.kennyy.com.br", "https://trypt-hifi-dl-456461932686.us-west1.run.app"];
const BROWSER: &str =
    "Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/114.0.0.0 Mobile Safari/537.36";
const DESKTOP: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/148.0.0.0 Safari/537.36";
const SEARCH_MS: i64 = 1_800_000;

#[derive(Clone)]
struct Instance {
    url: String,
    score: i32,
    failed_at: i64,
    version: Option<String>,
    active: u32,
}

struct Pool(Mutex<Vec<Instance>>);

pub struct Monochrome {
    api: Pool,
    streaming: Pool,
    qobuz: Pool,
    quality: String,
    qobuz_quality: Value,
}

impl Pool {
    fn new(urls: Vec<String>) -> Self {
        let instances = urls.into_iter().map(|url| Instance {
            url: url.strip_suffix('/').unwrap_or(&url).to_owned(),
            score: 100,
            failed_at: 0,
            version: None,
            active: 0,
        });
        Self(Mutex::new(instances.collect()))
    }

    fn len(&self) -> usize {
        self.0.lock().map_or(0, |pool| pool.len())
    }

    fn take(&self, minimum: Option<&str>) -> Option<(usize, String)> {
        let mut pool = self.0.lock().ok()?;
        let now = js::now_ms();
        let alive = |instance: &Instance| instance.score > 0 || now - instance.failed_at > 60_000;
        let recent = |instance: &Instance| {
            minimum.is_none_or(|wanted| instance.version.as_deref().is_some_and(|version| version >= wanted))
        };
        let mut candidates: Vec<usize> = (0..pool.len()).filter(|i| alive(&pool[*i]) && recent(&pool[*i])).collect();
        if candidates.is_empty() && minimum.is_some() {
            candidates = (0..pool.len()).filter(|i| alive(&pool[*i])).collect();
        }
        if candidates.is_empty() {
            candidates = (0..pool.len()).collect();
        }
        candidates.sort_by_key(|i| (-pool[*i].score, pool[*i].active));
        let top = candidates.len().min(5);
        let chosen = *candidates.get(rand::rng().random_range(0..top.max(1)))?;
        pool[chosen].active += 1;
        Some((chosen, pool[chosen].url.clone()))
    }

    fn change(&self, index: usize, apply: impl FnOnce(&mut Instance)) {
        if let Ok(mut pool) = self.0.lock()
            && let Some(instance) = pool.get_mut(index)
        {
            apply(instance);
        }
    }

    fn penalise(&self, index: usize, points: i32, failed: bool) {
        self.change(index, |instance| {
            instance.score = (instance.score - points).max(0);
            if failed {
                instance.failed_at = js::now_ms();
            }
        });
    }

    fn reward(&self, index: usize) {
        self.change(index, |instance| instance.score = (instance.score + 5).min(100));
    }
}

fn configured(config: &Value, key: &str) -> Option<Vec<String>> {
    let list = config[key].as_array().filter(|list| !list.is_empty())?;
    Some(list.iter().map(js::to_text).collect())
}

fn owned(list: &[&str]) -> Vec<String> {
    list.iter().map(|url| (*url).to_owned()).collect()
}

fn image(value: &Value, size: &str) -> Option<String> {
    let path = value.as_str().filter(|path| !path.is_empty())?.replace('-', "/");
    Some(format!("https://resources.tidal.com/images/{path}/{size}.jpg"))
}

fn author(item: &Value) -> Value {
    let name = js::at(item, "artist.name");
    if js::truthy(name) { name.clone() } else { "Unknown Artist".into() }
}

fn info_for(item: &Value, video: bool) -> Result<Value, String> {
    let id = &item["id"];
    if id.is_null() {
        return Err(String::from("Cannot read properties of undefined (reading 'toString')"));
    }
    let id = js::to_text(id);
    let kind = if video { "video" } else { "track" };
    let mut info = Map::new();
    info.insert(String::from("identifier"), id.clone().into());
    info.insert(String::from("isSeekable"), true.into());
    info.insert(String::from("author"), author(item));
    let length = item["duration"].as_f64().map_or(f64::NAN, |seconds| seconds * 1000.0);
    info.insert(String::from("length"), track::number(length));
    info.insert(String::from("isStream"), false.into());
    info.insert(String::from("position"), 0.into());
    if !video && js::truthy(&item["version"]) {
        let title = format!("{} ({})", js::to_text(&item["title"]), js::to_text(&item["version"]));
        info.insert(String::from("title"), title.into());
    } else if let Some(title) = item.get("title") {
        info.insert(String::from("title"), title.clone());
    }
    info.insert(String::from("uri"), format!("https://monochrome.tf/{kind}/{id}").into());
    let artwork =
        if video { image(&item["image"], "1280x720") } else { image(js::at(item, "album.cover"), "1280x1280") };
    info.insert(String::from("artworkUrl"), artwork.into());
    if video {
        info.insert(String::from("isrc"), Value::Null);
    } else if let Some(isrc) = item.get("isrc") {
        info.insert(String::from("isrc"), isrc.clone());
    }
    info.insert(String::from("sourceName"), "monochrome".into());
    track_of(info.into(), json!({}))
}

fn unavailable(item: &Value) -> bool {
    !js::truthy(item)
        || item["allowStreaming"] == false
        || item["streamReady"] == false
        || item["title"] == "Unavailable"
}

fn single(track: Value) -> Value {
    json!({"loadType": "track", "data": track})
}

fn stream_of(data: &Value) -> Option<String> {
    let text = |value: &Value| value.as_str().filter(|text| !text.is_empty()).map(str::to_owned);
    let (uri, manifest) = if data["data"].is_object() && data["data"].get("data").is_some() {
        let inner = &data["data"];
        let first = &inner["data"]["attributes"];
        let attributes = if js::truthy(first) { first } else { &inner["attributes"] };
        (text(&attributes["uri"]), text(&attributes["manifest"]))
    } else {
        let manifest = text(&data["manifest"])
            .or_else(|| text(&data["Manifest"]))
            .or_else(|| text(&data["attributes"]["manifest"]));
        (text(&data["attributes"]["uri"]), manifest)
    };
    if uri.is_some() {
        return uri;
    }
    let Some(manifest) = manifest else {
        return text(&data["OriginalTrackUrl"]).or_else(|| text(&data["originalTrackUrl"]));
    };
    let decoded = String::from_utf8_lossy(&lenient_base64(&manifest)).into_owned();
    if decoded.contains("<MPD") {
        return Some(format!("data:application/dash+xml;base64,{manifest}"));
    }
    let parsed: Value = serde_json::from_str(&decoded).ok()?;
    text(&parsed["urls"][0])
}

fn parsed(body: &Value) -> Result<Value, String> {
    match body.as_str() {
        Some(text) => serde_json::from_str(text).map_err(|error| error.to_string()),
        None => Ok(body.clone()),
    }
}

impl Monochrome {
    pub fn new(config: &Value) -> Self {
        let instances = configured(config, "instances").unwrap_or_else(|| owned(INSTANCES));
        let streaming = configured(config, "streamingInstances").unwrap_or_else(|| instances.clone());
        let qobuz = configured(config, "qobuzInstances").unwrap_or_else(|| owned(QOBUZ));
        let quality = config["quality"].as_str().filter(|quality| !quality.is_empty());
        let qobuz_quality = config["qobuzQuality"].clone();
        Self {
            api: Pool::new(instances),
            streaming: Pool::new(streaming),
            qobuz: Pool::new(qobuz),
            quality: quality.unwrap_or("LOSSLESS").to_owned(),
            qobuz_quality: if qobuz_quality.is_null() { 6.into() } else { qobuz_quality },
        }
    }

    async fn fetch(&self, app: &App, path: &str, pool: &Pool, minimum: Option<&str>) -> Option<Value> {
        let attempts = (pool.len() * 2).min(5);
        let mut last = String::from("null");
        for _ in 0..attempts {
            let (index, base) = pool.take(minimum)?;
            let call = Call::get(format!("{base}{path}"))
                .header("User-Agent", BROWSER)
                .header(
                    "Accept",
                    "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8",
                )
                .header("Accept-Language", "pt-BR,pt;q=0.9,en-US;q=0.8,en;q=0.7")
                .header("Referer", "https://monochrome.tf/")
                .http1()
                .timeout(5000);
            let reply = app.net.request(&call).await;
            pool.change(index, |instance| instance.active = instance.active.saturating_sub(1));
            let reply = match reply {
                Ok(reply) => reply,
                Err(reason) => {
                    pool.penalise(index, 30, true);
                    last = reason;
                    continue;
                }
            };
            if reply.status == 200 && js::truthy(&reply.body) {
                pool.reward(index);
                let version = &reply.body["version"];
                if js::truthy(version) {
                    pool.change(index, |instance| instance.version = Some(js::to_text(version)));
                }
                return Some(reply.body);
            }
            match reply.status {
                429 => {
                    pool.penalise(index, 20, true);
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                401 | 403 => pool.penalise(index, i32::MAX, true),
                _ => pool.penalise(index, 10, true),
            }
            last = reply.error.unwrap_or_else(|| format!("Status {}", reply.status));
        }
        log!("error", "Monochrome", "Exhausted all retries for {path}. Last failure: {last}");
        None
    }

    async fn find(&self, app: &App, query: &str, kind: &str) -> Loaded {
        log!("debug", "Monochrome", "Searching for {kind}: \"{query}\"");
        let key = format!("monochrome:search:{kind}:{query}");
        if let Some(cached) = app.track_cache.get(&key) {
            return Ok(cached);
        }
        let parameter = match kind {
            "album" => "al",
            "artist" => "a",
            "playlist" => "p",
            "video" => "v",
            _ => "s",
        };
        let path = format!("/search/?{parameter}={}", js::encode_uri_component(query));
        let Some(response) = self.fetch(app, &path, &self.api, None).await else { return Ok(empty()) };
        let list = match kind {
            "track" => "data.tracks.items",
            "video" => "data.videos.items",
            _ => "",
        };
        let items = js::at(&response, list).as_array().filter(|_| !list.is_empty());
        let mut results = Vec::new();
        for item in items.into_iter().flatten() {
            if kind == "track" && unavailable(item) {
                continue;
            }
            results.push(info_for(item, kind == "video")?);
        }
        let count = results.len();
        let result = if results.is_empty() { empty() } else { json!({"loadType": "search", "data": results}) };
        log!("debug", "Monochrome", "Search for \"{query}\" returned {count} results.");
        app.track_cache.set(&key, result.clone(), SEARCH_MS);
        Ok(result)
    }

    async fn by_isrc(&self, app: &App, isrc: &str) -> Loaded {
        log!("debug", "Monochrome", "Resolving ISRC: {isrc}");
        let path = format!("/search/?s={}", js::encode_uri_component(isrc));
        let response = self.fetch(app, &path, &self.api, None).await.unwrap_or_default();
        let items = js::at(&response, "data.tracks.items").as_array();
        let best = items.and_then(|items| items.iter().find(|item| item["isrc"] == isrc).or_else(|| items.first()));
        Ok(match best.filter(|item| !unavailable(item)) {
            Some(best) => single(info_for(best, false)?),
            None => empty(),
        })
    }

    async fn collection(&self, app: &App, kind: &str, id: &str) -> Loaded {
        log!("debug", "Monochrome", "Matched {kind} resolution for ID: {id}");
        let limit = app.setting("playback.maxPlaylistLength").as_u64().filter(|n| *n > 0).unwrap_or(1000);
        let mut tracks = Vec::new();
        let mut offset = 0;
        let mut total = f64::INFINITY;
        let mut name = String::from("Unknown Collection");
        while (tracks.len() as f64) < total && (tracks.len() as u64) < limit {
            let path = format!("/{kind}/?id={id}&offset={offset}&limit=100");
            let Some(response) = self.fetch(app, &path, &self.api, None).await else { break };
            let data = &response["data"];
            if data.is_null() {
                return Err(String::from("Cannot read properties of undefined (reading 'items')"));
            }
            if offset == 0 {
                let title = [&data["title"], &data["playlist"]["title"]];
                let title = title.into_iter().find(|title| js::truthy(title));
                name = title.map_or_else(|| String::from("Monochrome Collection"), js::to_text);
                let count = [&data["numberOfTracks"], &data["playlist"]["numberOfTracks"]];
                total = count.into_iter().find_map(Value::as_f64).unwrap_or_default();
            }
            let items = data["items"].as_array().map(Vec::as_slice).unwrap_or_default();
            if items.is_empty() {
                break;
            }
            for entry in items {
                let item = if js::truthy(&entry["item"]) { &entry["item"] } else { entry };
                if !js::truthy(&item["id"]) || unavailable(item) {
                    continue;
                }
                tracks.push(info_for(item, false)?);
            }
            if items.len() < 100 {
                break;
            }
            offset += items.len();
        }
        log!("debug", "Monochrome", "Resolved {kind} \"{name}\" with {} tracks.", tracks.len());
        if tracks.is_empty() {
            return Ok(empty());
        }
        let data = json!({"info": {"name": name, "selectedTrack": 0}, "pluginInfo": {}, "tracks": tracks});
        Ok(json!({"loadType": "playlist", "data": data}))
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        log!("debug", "Monochrome", "Resolving URL: {url}");
        if let Some(isrc) = url.strip_prefix("isrc:") {
            return self.by_isrc(app, isrc).await;
        }
        if let Some((_, kind, id)) = regex_captures!("(track|video)/([0-9]+)", url) {
            let video = kind == "video";
            let endpoint = if video { "video" } else { "info" };
            log!("debug", "Monochrome", "Matched direct {endpoint} resolution for ID: {id}");
            let response = self.fetch(app, &format!("/{endpoint}/?id={id}"), &self.api, None).await;
            let data = response.as_ref().map(|response| &response["data"]).filter(|data| js::truthy(data));
            return Ok(match data {
                Some(data) => single(info_for(data, video)?),
                None => empty(),
            });
        }
        if let Some((_, kind, id)) = regex_captures!("(album|playlist)/([a-f0-9-]+|[0-9]+)", url) {
            return self.collection(app, kind, id).await;
        }
        Ok(empty())
    }

    async fn proxied(&self, app: &App, index: usize, base: &str, isrc: &str) -> Result<Option<String>, String> {
        let request = |url: String| {
            Call::get(url)
                .header("User-Agent", DESKTOP)
                .header("Accept", "*/*")
                .header("Accept-Language", "en;q=0.8")
                .header("Origin", "https://monochrome.tf")
                .header("Referer", "https://monochrome.tf/")
                .header("Pragma", "no-cache")
                .header("Cache-Control", "no-cache")
                .http1()
                .timeout(5000)
        };
        let url = format!("{base}/api/get-music?q={}&offset=0", js::encode_uri_component(isrc));
        let reply = app.net.request(&request(url)).await?;
        if reply.status != 200 || !js::truthy(&reply.body) {
            self.qobuz.penalise(index, 10, true);
            return Ok(None);
        }
        let found = parsed(&reply.body)?;
        let id = js::at(&found, "data.tracks.items.0.id");
        if !js::truthy(id) {
            self.qobuz.penalise(index, 5, false);
            return Ok(None);
        }
        let url = format!(
            "{base}/api/download-music?track_id={}&quality={}",
            js::to_text(id),
            js::to_text(&self.qobuz_quality)
        );
        let reply = app.net.request(&request(url)).await?;
        if reply.status != 200 || !js::truthy(&reply.body) {
            self.qobuz.penalise(index, 10, true);
            return Ok(None);
        }
        let download = parsed(&reply.body)?;
        let url = js::at(&download, "data.url").as_str().filter(|url| !url.is_empty());
        match url {
            Some(_) => self.qobuz.reward(index),
            None => self.qobuz.penalise(index, 5, false),
        }
        Ok(url.map(str::to_owned))
    }

    async fn via_qobuz(&self, app: &App, isrc: &str) -> Option<String> {
        let pool: Vec<(usize, String)> = self.qobuz.0.lock().ok().map(|pool| {
            pool.iter()
                .enumerate()
                .filter(|(_, instance)| instance.score > 0)
                .map(|(index, instance)| (index, instance.url.clone()))
                .collect()
        })?;
        if pool.is_empty() {
            log!("warn", "Monochrome", "No Qobuz proxy instances available.");
        }
        for (index, base) in pool {
            match self.proxied(app, index, &base, isrc).await {
                Ok(Some(url)) => {
                    log!("debug", "Monochrome", "Qobuz proxy resolved track {isrc} via {base}");
                    return Some(url);
                }
                Ok(None) => {}
                Err(reason) => {
                    self.qobuz.penalise(index, 20, true);
                    log!("error", "Monochrome", "Qobuz proxy error for {isrc} on {base}: {reason}");
                }
            }
        }
        None
    }

    fn manifest_path(&self, identifier: &str, video: bool) -> String {
        let mut query = Serializer::new(String::new());
        query
            .append_pair("id", identifier)
            .append_pair("adaptive", "true")
            .append_pair("manifestType", "MPEG_DASH")
            .append_pair("uriScheme", "HTTPS")
            .append_pair("usage", "PLAYBACK");
        if video {
            query.append_pair("quality", "HIGH");
        } else {
            for format in ["HEAACV1", "AACLC", "FLAC"] {
                query.append_pair("formats", format);
            }
            if self.quality == "HI_RES_LOSSLESS" {
                query.append_pair("formats", "FLAC_HIRES");
            }
        }
        let endpoint = if video { "/video/" } else { "/trackManifests/" };
        format!("{endpoint}?{}", query.finish())
    }

    async fn stream(&self, app: &App, track: &TrackInfo) -> Loaded {
        let video = track.uri.as_deref().is_some_and(|uri| uri.contains("/video/"));
        if !video
            && let Some(isrc) = track.isrc.as_deref().filter(|isrc| !isrc.is_empty())
            && let Some(url) = self.via_qobuz(app, isrc).await
        {
            let lossless = self.qobuz_quality.as_f64().is_some_and(|quality| quality > 5.0);
            let format = if lossless { "audio/flac" } else { "audio/mpeg" };
            return Ok(json!({"url": url, "protocol": "https", "format": format}));
        }
        let path = self.manifest_path(&track.identifier, video);
        let response = self.fetch(app, &path, &self.streaming, Some("2.7")).await;
        if let Some(uri) = response.as_ref().and_then(stream_of) {
            let protocol = if uri.contains(".mpd") {
                "dash"
            } else if uri.contains(".m3u8") {
                "hls"
            } else {
                "http"
            };
            return Ok(json!({"url": uri, "protocol": protocol}));
        }
        Ok(exception("Failed to fetch playback manifest", "fault"))
    }
}

impl Source for Monochrome {
    fn traits(&self) -> Traits {
        Traits {
            search_terms: &["mcsearch"],
            patterns: vec![Regex::clone(&SITE), Regex::clone(&TIDAL)],
            priority: 100,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async {
            log!(
                "info",
                "Monochrome",
                "Source is ready with {} API and {} streaming instances.",
                self.api.len(),
                self.streaming.len()
            );
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, _term: &'a str, kind: &'a str) -> Task<'a, Loaded> {
        async move { self.find(app, query, kind).await }.boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move { self.load(app, url).await }.boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let url = request.url;
            let call = Call::get(url).header("User-Agent", STREAM_AGENT);
            if request.protocol == "dash" || url.contains(".mpd") {
                let feed = dash::open(app, call, request.start);
                return Ok(AudioStream::new(feed, Some(String::from("fmp4-buffered"))));
            }
            if request.protocol == "hls" || url.contains(".m3u8") {
                let hls = Hls {
                    url: url.to_owned(),
                    headers: call.header("Referer", "https://tidal.com/").headers,
                    segmented: true,
                    start: request.start,
                    ..Hls::default()
                };
                return Ok(AudioStream::new(hls::open(app, hls), Some(String::from("fmp4-buffered"))));
            }
            let has = |names: &[&str]| names.iter().any(|name| url.contains(name));
            let kind = match () {
                () if has(&[".flac"]) => "audio/flac",
                () if has(&[".m4a", ".mp4"]) => "audio/mp4",
                () if has(&[".ogg", ".opus"]) => "audio/ogg",
                () => "audio/mpeg",
            };
            Ok(streams::fetch(app, call.http1(), streams::any).await?.typed(kind))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move { self.stream(app, track).await }.boxed()
    }
}
