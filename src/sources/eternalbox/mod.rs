mod beats;
mod jukebox;

use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex};
use serde_json::{Map, Value, json};
use url::Url;

use super::{Audio, Loaded, Source, Task, Traits, Want, empty, exception, track_of};
use crate::app::App;
use crate::audio::input::Output;
use crate::js;
use crate::log;
use crate::net::{Call, Net, Reply};
use crate::streams::{self, AudioStream, StreamRequest};
use crate::track::TrackInfo;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::mpsc::unbounded_channel;

use self::beats::{Analysis, Tuning};
use self::jukebox::{Chances, Jukebox};

static PAGE: Lazy<Regex> = lazy_regex!(
    r"https?://(?:www\.)?(?:eternalboxmirror\.xyz|eternalbox\.floriegl\.tech|eternal\.floriegl\.tech|forever\.reheated\.org|jukebox\.justdavi\.dev|eternalbox\.dev)/jukebox_go\.html\?id=([A-Za-z0-9]+)"i
);
static ANALYSIS: Lazy<Regex> = lazy_regex!(
    r"https?://(?:www\.)?(?:eternalboxmirror\.xyz|eternalbox\.floriegl\.tech|eternal\.floriegl\.tech|forever\.reheated\.org|jukebox\.justdavi\.dev|eternalbox\.dev)/api/analysis/analyse/([A-Za-z0-9]+)"i
);
static AUDIO: Lazy<Regex> = lazy_regex!(
    r"https?://(?:www\.)?(?:eternalboxmirror\.xyz|eternalbox\.floriegl\.tech|eternal\.floriegl\.tech|forever\.reheated\.org|jukebox\.justdavi\.dev|eternalbox\.dev)/api/audio/jukebox/([A-Za-z0-9]+)"i
);
static LOCATION: Lazy<Regex> = lazy_regex!(
    r"https?://(?:www\.)?(?:eternalboxmirror\.xyz|eternalbox\.floriegl\.tech|eternal\.floriegl\.tech|forever\.reheated\.org|jukebox\.justdavi\.dev|eternalbox\.dev)/api/audio/jukebox/([A-Za-z0-9]+)/location"i
);
static PATH_ID: Lazy<Regex> = lazy_regex!(r"/analyse/([A-Za-z0-9]+)"i);
static JUKEBOX_ID: Lazy<Regex> = lazy_regex!(r"/jukebox/([A-Za-z0-9]+)"i);

const LARGEST_CACHE: u64 = 20 * 1024 * 1024;
const MOST_ANALYSES: usize = 16;
const DEFAULT_BASE: &str = "https://eternalboxmirror.xyz";
const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0.0.0 Safari/537.36";

pub struct Eternalbox {
    base: String,
    results: Option<Value>,
    enrich: bool,
    infinite: bool,
    summary: bool,
    analysis: bool,
    most_reconnects: u64,
    reconnect_delay: Duration,
    endless: bool,
    largest: usize,
    tuning: Arc<Tuning>,
    chances: Arc<Chances>,
    cache: Mutex<Cache>,
}

#[derive(Default)]
struct Cache {
    analyses: HashMap<String, Arc<Analysis>>,
    ready: HashMap<String, Arc<Jukebox>>,
}

fn either<'a>(candidates: &[&'a Value]) -> Option<&'a Value> {
    candidates.iter().copied().find(|value| js::truthy(value))
}

fn or_null(candidates: &[&Value]) -> Value {
    either(candidates).cloned().unwrap_or(Value::Null)
}

fn on_unless_off(value: &Value) -> bool {
    value.is_null() || js::truthy(value)
}

fn looks_like_id(value: &str) -> bool {
    (10..=40).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn id_of(input: &str) -> Option<String> {
    if let Some(id) = input.strip_prefix("eternalbox:").or_else(|| input.strip_prefix("ebox:")) {
        return Some(id.to_owned()).filter(|id| !id.is_empty());
    }
    let url = Url::parse(input).ok()?;
    if let Some((_, id)) = url.query_pairs().find(|(name, _)| name == "id")
        && !id.is_empty()
    {
        return Some(id.into_owned());
    }
    let found = PATH_ID.captures(url.path()).or_else(|| JUKEBOX_ID.captures(url.path()))?;
    found.get(1).map(|id| id.as_str().to_owned())
}

fn items(body: &Value) -> &[Value] {
    let results = &body["results"];
    let lists = [body, results, &body["data"], &body["tracks"], &body["items"], &results["items"], &results["data"]];
    lists.into_iter().find_map(Value::as_array).map_or(&[], Vec::as_slice)
}

fn counted(analysis: &Value, name: &str) -> Value {
    match analysis[name].as_array().map_or(0, Vec::len) {
        0 => Value::Null,
        count => count.into(),
    }
}

fn summarised(analysis: &Value, length: i64) -> Value {
    let duration = if length > 0 { Value::from(length) } else { Value::Null };
    let of = |name: &str| if js::truthy(analysis) { counted(analysis, name) } else { Value::Null };
    json!({
        "durationMs": duration,
        "beats": of("beats"),
        "bars": of("bars"),
        "sections": of("sections"),
        "tatums": of("tatums"),
        "segments": of("segments")
    })
}

fn length_of(info: &Value, analysis: &Value) -> i64 {
    let stated = [&info["duration"], &info["length"]].into_iter().find(|value| !value.is_null());
    let stated = stated.map_or(Some(-1), |value| js::parse_int(&js::to_text(value)));
    let summary = &analysis["audio_summary"]["duration"];
    let summary = (!summary.is_null()).then(|| js::parse_float(&js::to_text(summary))).flatten();
    let summary = summary.filter(|seconds| seconds.is_finite());
    match stated.filter(|duration| *duration > 0) {
        Some(duration) => duration,
        None => summary.map_or(-1, |seconds| js::round(seconds * 1000.0) as i64),
    }
}

fn headers(id: &str, base: &str) -> [(&'static str, String); 4] {
    [
        ("Accept", String::from("*/*")),
        ("Referer", format!("{base}/jukebox_go.html?id={id}")),
        ("Origin", base.to_owned()),
        ("User-Agent", AGENT.to_owned()),
    ]
}

impl Eternalbox {
    pub fn new(config: &Value) -> Self {
        let base = config["baseUrl"].as_str().filter(|base| !base.is_empty()).unwrap_or(DEFAULT_BASE);
        Self {
            base: base.to_owned(),
            results: config.get("searchResults").filter(|value| js::truthy(value)).cloned(),
            enrich: js::truthy(&config["enrichSpotify"]),
            infinite: on_unless_off(&config["infiniteStream"]),
            summary: on_unless_off(&config["includeAnalysisSummary"]),
            analysis: on_unless_off(&config["includeAnalysis"]),
            most_reconnects: config["maxReconnects"].as_u64().unwrap_or_default(),
            reconnect_delay: Duration::from_millis(config["reconnectDelayMs"].as_u64().unwrap_or(1000)),
            endless: config["eternalStream"].as_bool().unwrap_or(true),
            largest: usize::try_from(config["cacheMaxBytes"].as_u64().unwrap_or(LARGEST_CACHE)).unwrap_or(usize::MAX),
            tuning: Arc::new(Tuning::new(config)),
            chances: Arc::new(Chances::new(config)),
            cache: Mutex::default(),
        }
    }

    fn with_cache<R>(&self, act: impl FnOnce(&mut Cache) -> R) -> R {
        act(&mut self.cache.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn remember(&self, id: &str, analysis: Arc<Analysis>) {
        self.with_cache(|cache| {
            if cache.analyses.len() >= MOST_ANALYSES {
                cache.analyses.clear();
            }
            cache.analyses.insert(id.to_owned(), analysis);
        });
    }

    async fn whole_song(&self, app: &App, call: &Call) -> Option<Vec<u8>> {
        let mut response = app.net.stream(call).await.ok().filter(|response| response.status().as_u16() < 400)?;
        let mut song = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) if song.len() + chunk.len() <= self.largest => song.extend_from_slice(&chunk),
                Ok(Some(_)) => {
                    log!("error", "Eternalbox", "Cache download failed: Cache limit exceeded");
                    return None;
                }
                Ok(None) => return Some(song),
                Err(reason) => {
                    log!("error", "Eternalbox", "Cache download failed: {reason}");
                    return None;
                }
            }
        }
    }

    async fn jukebox(&self, app: &App, id: &str, call: &Call) -> Result<Option<Arc<Jukebox>>, String> {
        let (ready, known) = self.with_cache(|cache| (cache.ready.get(id).cloned(), cache.analyses.get(id).cloned()));
        if ready.is_some() {
            return Ok(ready);
        }
        let analysis = match known {
            Some(analysis) => Some(analysis),
            None => Analysis::read(&self.analysed(app, id, &self.base).await?["analysis"]).map(Arc::new),
        };
        let Some(analysis) = analysis else { return Ok(None) };
        let Some(song) = self.whole_song(app, call).await else { return Ok(None) };
        let tuning = Arc::clone(&self.tuning);
        let built = tokio::task::spawn_blocking(move || Jukebox::new(&analysis, &tuning, song)).await;
        let jukebox = match built.map_err(|reason| reason.to_string())? {
            Ok(jukebox) if jukebox.size <= self.largest => Arc::new(jukebox),
            Ok(_) => return Ok(None),
            Err(reason) => {
                log!("debug", "Eternalbox", "No endless version of {id}: {reason}");
                return Ok(None);
            }
        };
        self.with_cache(|cache| {
            let used: usize = cache.ready.values().map(|jukebox| jukebox.size).sum();
            if used + jukebox.size > self.largest {
                cache.ready.clear();
            }
            cache.analyses.remove(id);
            cache.ready.insert(id.to_owned(), Arc::clone(&jukebox));
        });
        Ok(Some(jukebox))
    }

    fn base_of(&self, input: &str) -> String {
        match Url::parse(input) {
            Ok(url) if url.scheme().starts_with("http") => url.origin().ascii_serialization(),
            _ => self.base.clone(),
        }
    }

    async fn get(&self, app: &App, url: &str) -> Result<Reply, String> {
        app.net.request(&Call::get(url).header("Accept", "application/json").http1()).await
    }

    fn build(&self, payload: &Value, id: &str, source: Value, spotify: &Value, base: &str) -> Loaded {
        let info = &payload["info"];
        let analysis = &payload["analysis"];
        let artists = spotify["artists"].as_array().map(|artists| {
            let names = artists.iter().map(|artist| &artist["name"]).filter(|name| js::truthy(name));
            Value::String(names.map(js::to_text).collect::<Vec<_>>().join(", "))
        });
        let artists = artists.unwrap_or_default();
        let unknown = Value::from("Unknown");
        let length = length_of(info, analysis);
        let page = Value::String(format!("{base}/jukebox_go.html?id={id}"));
        let image = &spotify["album"]["images"][0]["url"];
        let isrc = &spotify["external_ids"]["isrc"];
        let track = json!({
            "identifier": id,
            "isSeekable": !self.infinite,
            "author": or_null(&[&artists, &info["artist"], &info["author"], &unknown]),
            "length": if self.infinite { -1 } else { length },
            "isStream": self.infinite,
            "position": 0,
            "title": or_null(&[&spotify["name"], &info["title"], &info["name"], &unknown]),
            "uri": or_null(&[&info["url"], &page]),
            "artworkUrl": or_null(&[image, &info["artwork"], &info["image"]]),
            "isrc": or_null(&[isrc, &info["isrc"]]),
            "sourceName": "eternalbox"
        });
        let mut plugin = Map::new();
        let mut set = |name: &str, value: Value| plugin.insert(name.to_owned(), value);
        set("service", or_null(&[&info["service"]]));
        set("sourceUrl", or_null(&[&info["url"]]));
        set("analysisUrl", format!("{base}/api/analysis/analyse/{id}").into());
        set("streamUrl", format!("{base}/api/audio/jukebox/{id}").into());
        set("ogAudioSourceUrl", format!("{base}/api/audio/jukebox/{id}/location").into());
        set("ogAudioSource", source);
        if self.summary {
            set("analysisSummary", summarised(analysis, length));
        }
        if js::truthy(spotify) {
            let own = Value::from(id);
            set(
                "spotify",
                json!({
                    "id": or_null(&[&spotify["id"], &own]),
                    "url": or_null(&[&spotify["external_urls"]["spotify"], &info["url"]]),
                    "isrc": or_null(&[isrc]),
                    "artworkUrl": or_null(&[image]),
                    "durationMs": or_null(&[&spotify["duration_ms"]]),
                    "previewUrl": or_null(&[&spotify["preview_url"]])
                }),
            );
        }
        if self.analysis && js::truthy(analysis) {
            set("analysis", analysis.clone());
        }
        track_of(track, Value::Object(plugin))
    }

    async fn analysed(&self, app: &App, id: &str, base: &str) -> Result<Value, String> {
        let reply = self.get(app, &format!("{base}/api/analysis/analyse/{id}")).await?;
        Ok(if reply.status == 200 { reply.body } else { Value::Null })
    }

    async fn located(&self, app: &App, id: &str, base: &str) -> Value {
        match self.get(app, &format!("{base}/api/audio/jukebox/{id}/location")).await {
            Ok(reply) if reply.status == 200 => or_null(&[&reply.body["url"]]),
            _ => Value::Null,
        }
    }

    async fn enrichment(&self, app: &App, id: &str) -> Value {
        if !self.enrich {
            return Value::Null;
        }
        let Some(spotify) = app.sources.spotify(app).await else { return Value::Null };
        spotify.official_track(app, id).await.unwrap_or_default()
    }

    async fn loaded(&self, app: &App, url: &str) -> Loaded {
        let Some(id) = id_of(url) else { return Ok(empty()) };
        let base = self.base_of(url);
        let (payload, source) = tokio::join!(self.analysed(app, &id, &base), self.located(app, &id, &base));
        let payload = payload?;
        let info = &payload["info"];
        if !js::truthy(info) {
            return Ok(empty());
        }
        let spotify = if info["service"] == "SPOTIFY" {
            let linked = either(&[&info["id"]]).map_or_else(|| id.clone(), js::to_text);
            self.enrichment(app, &linked).await
        } else {
            Value::Null
        };
        if self.endless
            && let Some(analysis) = Analysis::read(&payload["analysis"])
        {
            self.remember(&id, Arc::new(analysis));
        }
        Ok(json!({"loadType": "track", "data": self.build(&payload, &id, source, &spotify, &base)?}))
    }

    async fn found(&self, app: &App, query: &str) -> Loaded {
        let limit = self.results.clone().unwrap_or_else(|| {
            let shared = app.setting("search.maxResults");
            if js::truthy(shared) { shared.clone() } else { 10.into() }
        });
        let url = format!(
            "{}/api/analysis/search?query={}&results={}",
            self.base,
            js::encode_uri_component(query),
            js::to_text(&limit)
        );
        let reply = self.get(app, &url).await?;
        if reply.status != 200 {
            return Ok(empty());
        }
        let mut tracks = Vec::new();
        for item in items(&reply.body) {
            let info = either(&[&item["info"], &item["track"]]).unwrap_or(item);
            let Some(id) = either(&[&info["id"], &item["id"]]).map(js::to_text) else { continue };
            let payload = json!({"info": info});
            tracks.push(self.build(&payload, &id, Value::Null, &Value::Null, &self.base)?);
        }
        Ok(if tracks.is_empty() { empty() } else { json!({"loadType": "search", "data": tracks}) })
    }

    fn reported(what: &str, reason: String) -> Value {
        log!("error", "Eternalbox", "{what} failed: {reason}");
        json!({"loadType": "error", "exception": {"message": reason, "severity": "fault"}})
    }
}

async fn repeated(net: Arc<Net>, call: Call, most: u64, delay: Duration, output: Output) -> Result<(), String> {
    let mut reconnects = 0;
    loop {
        let played = match net.stream(&call).await {
            Ok(response) if response.status().as_u16() >= 400 => {
                Err(format!("Stream request failed with status {}", response.status().as_u16()))
            }
            Ok(response) => streams::pump(response, &output).await,
            Err(reason) => Err(reason),
        };
        match played {
            Ok(false) => return Ok(()),
            Ok(true) => {}
            Err(reason) => log!("error", "Eternalbox", "Stream error: {reason}"),
        }
        if most > 0 && reconnects >= most {
            return Ok(());
        }
        reconnects += 1;
        tokio::select! {
            () = tokio::time::sleep(delay) => {}
            () = output.closed() => return Ok(()),
        }
    }
}

impl Source for Eternalbox {
    fn traits(&self) -> Traits {
        let patterns = [&PAGE, &ANALYSIS, &AUDIO, &LOCATION];
        Traits {
            search_terms: &["eternalbox", "ebox", "jukebox"],
            patterns: patterns.into_iter().map(|pattern| Regex::clone(pattern)).collect(),
            priority: 60,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async {
            log!("info", "Sources", "Loaded Eternalbox source.");
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move {
            if query.is_empty() {
                return Ok(empty());
            }
            let answer = if looks_like_id(query) {
                return self.resolve(app, &format!("{}/jukebox_go.html?id={query}", self.base)).await;
            } else {
                self.found(app, query).await
            };
            answer.or_else(|reason| Ok(Self::reported("Search", reason)))
        }
        .boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move { self.loaded(app, url).await.or_else(|reason| Ok(Self::reported("Resolve", reason))) }.boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let id = id_of(request.url).unwrap_or_default();
            let mut call = Call::get(request.url).http1();
            for (name, value) in headers(&id, &self.base_of(request.url)) {
                call = call.header(name, value);
            }
            for (name, value) in js::at(request.data, "headers").as_object().into_iter().flatten() {
                call = call.header(name, js::to_text(value));
            }
            if self.endless && !id.is_empty() {
                let whole = call.clone().to(&format!("{}/api/audio/jukebox/{id}", self.base));
                if let Some(jukebox) = self.jukebox(app, &id, &whole).await? {
                    let (sender, notices) = unbounded_channel();
                    let chances = Arc::clone(&self.chances);
                    let feed = streams::produce(|output| async move {
                        jukebox.play(&id, &chances, output, sender).await;
                        Ok(())
                    });
                    return Ok(AudioStream { feed, kind: Some(String::from("audio/aac")), notices: Some(notices) });
                }
            }
            let (net, most, delay) = (Arc::clone(&app.net), self.most_reconnects, self.reconnect_delay);
            let feed = streams::produce(|output| repeated(net, call, most, delay, output));
            Ok(AudioStream::new(feed, Some(String::from("audio/mp4; codecs=\"mp4a.40.2\""))))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, _app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move {
            let uri = track.uri.as_deref().unwrap_or_default();
            let id = Some(track.identifier.clone()).filter(|id| !id.is_empty()).or_else(|| id_of(uri));
            let Some(id) = id else {
                return Ok(exception("Missing Eternalbox id for stream URL.", "common"));
            };
            let base = self.base_of(uri);
            let sent = headers(&id, &base).into_iter().map(|(name, value)| (name.to_owned(), value.into()));
            Ok(json!({
                "url": format!("{base}/api/audio/jukebox/{id}"),
                "protocol": "https",
                "format": "m4a",
                "additionalData": {"headers": sent.collect::<Map<String, Value>>()}
            }))
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_read_from_links_and_prefixes() {
        assert_eq!(id_of("https://eternalboxmirror.xyz/jukebox_go.html?id=abc123").as_deref(), Some("abc123"));
        assert_eq!(id_of("https://eternalbox.dev/api/audio/jukebox/XyZ9/location").as_deref(), Some("XyZ9"));
        assert_eq!(id_of("ebox:abc").as_deref(), Some("abc"));
        assert_eq!(id_of("not a link"), None);
    }

    #[test]
    fn length_falls_back_to_the_analysis_summary() {
        let analysis = json!({"audio_summary": {"duration": 320.3574}});
        assert_eq!(length_of(&json!({"duration": "1000"}), &analysis), 1000);
        assert_eq!(length_of(&json!({"duration": 0}), &analysis), 320_357);
        assert_eq!(length_of(&json!({}), &Value::Null), -1);
    }
}
