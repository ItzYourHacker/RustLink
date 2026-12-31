pub mod amazonmusic;
pub mod anghami;
pub mod applemusic;
pub mod audiomack;
pub mod audius;
pub mod bandcamp;
pub mod bilibili;
pub mod bluesky;
pub mod deezer;
pub mod eternalbox;
pub mod flowery;
pub mod gaana;
pub mod genius;
pub mod google_tts;
pub mod googledrive;
pub mod http;
pub mod iheartradio;
pub mod instagram;
pub mod jiosaavn;
pub mod kwai;
pub mod lastfm;
pub mod lazypytts;
pub mod letrasmus;
pub mod local;
pub mod mixcloud;
pub mod monochrome;
pub mod netease;
pub mod newgrounds;
pub mod nicovideo;
pub mod pandora;
pub mod pinterest;
pub mod pipertts;
pub mod qobuz;
pub mod reddit;
pub mod rss;
pub mod shazam;
pub mod songlink;
pub mod soundcloud;
pub mod spotify;
mod spotify_auth;
pub mod telegram;
pub mod tidal;
pub mod tiktok;
pub mod tumblr;
pub mod twitch;
pub mod twitter;
pub mod vimeo;
pub mod vkmusic;
pub mod wbi;
pub mod yandexmusic;
pub mod youtube;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::alphabet::STANDARD;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};

use futures_util::future::{BoxFuture, Either, join_all, ready, select};
use futures_util::stream::FuturesUnordered;
use futures_util::{FutureExt, StreamExt};
use lazy_regex::{Regex, regex_is_match};
use serde_json::{Map, Value, json};
use tokio::sync::OnceCell;

use crate::app::App;
use crate::audio::input::Feed;
use crate::js;
use crate::log;
use crate::matching;
use crate::streams::{self, AudioStream, StreamRequest};
use crate::track::{self, TrackInfo};

pub type Loaded = Result<Value, String>;
pub type Audio = Result<AudioStream, String>;
pub type Task<'a, T> = BoxFuture<'a, T>;

const HIGH_QUALITY: &[&str] = &["tidal", "qobuz", "applemusic", "deezer"];
const SEARCH_KINDS: &[&str] = &["playlist", "artist", "album", "channel", "track"];

tokio::task_local! {
    static RESOLVING: HashSet<String>;
    static AT_PLAYER: ();
}

#[derive(Default)]
pub struct Traits {
    pub other_names: &'static [&'static str],
    pub search_terms: &'static [&'static str],
    pub patterns: Vec<Regex>,
    pub priority: i32,
}

#[derive(Clone, Copy, Default)]
pub struct Want {
    pub itag: Option<f64>,
    pub refresh: bool,
    pub unchecked: bool,
}

pub trait Source: Send + Sync {
    fn traits(&self) -> Traits;
    fn setup<'a>(&'a self, app: &'a App) -> Task<'a, bool>;
    fn search<'a>(&'a self, app: &'a App, query: &'a str, term: &'a str, kind: &'a str) -> Task<'a, Loaded>;
    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded>;
    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, want: Want) -> Task<'a, Loaded>;
    fn audio<'a>(&'a self, _app: &'a App, _request: StreamRequest<'a>) -> Task<'a, Audio> {
        async { Err(String::from("This source does not stream audio.")) }.boxed()
    }
    fn ranged<'a>(&'a self, app: &'a App, data: &'a Value) -> BoxFuture<'a, Result<Feed, String>> {
        streams::ranged(app, data).boxed()
    }
    fn chapters<'a>(&'a self, _app: &'a App, _track: &'a TrackInfo) -> Task<'a, Vec<Value>> {
        async { Vec::new() }.boxed()
    }
    fn upkeep<'a>(&'a self, _app: &'a App) -> Task<'a, ()> {
        async {}.boxed()
    }
    fn as_youtube(&self) -> Option<&youtube::YouTube> {
        None
    }
    fn as_songlink(&self) -> Option<&songlink::SongLink> {
        None
    }
    fn as_spotify(&self) -> Option<&spotify::Spotify> {
        None
    }
}

struct Entry {
    name: String,
    source: Arc<dyn Source>,
}

struct Pattern {
    regex: Regex,
    entry: usize,
    priority: i32,
}

#[derive(Default)]
struct Registry {
    entries: Vec<Entry>,
    names: HashMap<String, usize>,
    terms: HashMap<String, usize>,
    patterns: Vec<Pattern>,
}

impl Registry {
    fn entry(&self, name: &str) -> Option<&Entry> {
        self.names.get(name).map(|index| &self.entries[*index])
    }
}

fn place(app: &App) -> &'static str {
    let is_playing = AT_PLAYER.try_with(|()| ()).is_ok();
    if app.has_source_worker() && !is_playing { "finding" } else { "playing" }
}

pub fn at_player<T>(task: impl Future<Output = T>) -> impl Future<Output = T> {
    AT_PLAYER.scope((), task)
}

pub fn plain_info(track: &TrackInfo) -> Value {
    serde_json::to_value(track::DecodedInfo(track)).unwrap_or_default()
}

#[derive(Default)]
pub struct Sources {
    registry: OnceCell<Registry>,
}

pub fn empty() -> Value {
    json!({"loadType": "empty", "data": {}})
}

pub fn failure(message: &str, severity: &str, cause: Option<&str>) -> Value {
    let mut exception = Map::new();
    exception.insert(String::from("message"), message.into());
    exception.insert(String::from("severity"), severity.into());
    if let Some(cause) = cause {
        exception.insert(String::from("cause"), cause.into());
    }
    json!({"loadType": "error", "exception": exception})
}

pub async fn ahead<A, B>(
    first: impl Future<Output = A>,
    later: impl Future<Output = B>,
) -> (A, impl Future<Output = B>) {
    match select(Box::pin(first), Box::pin(later)).await {
        Either::Left((value, later)) => (value, Either::Left(later)),
        Either::Right((early, first)) => (first.await, Either::Right(ready(early))),
    }
}

pub fn info_of(value: &Value) -> TrackInfo {
    let text = |name: &str| value.get(name).map(js::to_text).unwrap_or_default();
    let nullable = |name: &str| value.get(name).filter(|value| !value.is_null()).map(js::to_text);
    TrackInfo {
        identifier: text("identifier"),
        is_seekable: value.get("isSeekable").is_some_and(js::truthy),
        author: text("author"),
        length: value.get("length").and_then(Value::as_f64).unwrap_or(f64::NAN),
        is_stream: value.get("isStream").is_some_and(js::truthy),
        position: value.get("position").and_then(Value::as_f64).unwrap_or_default(),
        title: text("title"),
        uri: nullable("uri"),
        artwork_url: nullable("artworkUrl"),
        isrc: nullable("isrc"),
        source_name: text("sourceName"),
        audio_track: None,
    }
}

pub fn track_of(info: Value, plugin_info: Value) -> Loaded {
    let encoded = track::encode(&info_of(&info), &[])?;
    Ok(json!({"encoded": encoded, "info": info, "pluginInfo": plugin_info}))
}

fn load_type(result: &Value) -> &str {
    js::at(result, "loadType").as_str().unwrap_or_default()
}

pub fn found_tracks(result: &Value) -> &[Value] {
    match (load_type(result), js::at(result, "data").as_array()) {
        ("search", Some(tracks)) => tracks,
        _ => &[],
    }
}

fn add_user_data(track: &mut Value) {
    if let Some(track) = track.as_object_mut()
        && track.get("userData").is_none_or(Value::is_null)
    {
        track.insert(String::from("userData"), json!({}));
    }
}

fn build(name: &str, app: &App) -> Option<Arc<dyn Source>> {
    let config = app.setting("sources").get(name).cloned().unwrap_or_default();
    match name {
        "audius" => Some(Arc::new(audius::Audius::new(&config))),
        "audiomack" => Some(Arc::new(audiomack::Audiomack)),
        "google-tts" => Some(Arc::new(google_tts::GoogleTts::new(&config))),
        "googledrive" => Some(Arc::new(googledrive::GoogleDrive::new(&config))),
        "http" => Some(Arc::new(http::Http::new(&config))),
        "netease" => Some(Arc::new(netease::Netease)),
        "newgrounds" => Some(Arc::new(newgrounds::Newgrounds)),
        "nicovideo" => Some(Arc::new(nicovideo::NicoVideo)),
        "anghami" => Some(Arc::new(anghami::Anghami::new(&config))),
        "bandcamp" => Some(Arc::new(bandcamp::Bandcamp)),
        "bluesky" => Some(Arc::new(bluesky::Bluesky::new(&config))),
        "kwai" => Some(Arc::new(kwai::Kwai)),
        "local" => Some(Arc::new(local::Local::new(&config))),
        "twitch" => Some(Arc::new(twitch::Twitch::new())),
        "genius" => Some(Arc::new(genius::Genius)),
        "gaana" => Some(Arc::new(gaana::Gaana::new(&config))),
        "lastfm" => Some(Arc::new(lastfm::LastFm::new(&config))),
        "letrasmus" => Some(Arc::new(letrasmus::LetrasMus)),
        "iheartradio" => Some(Arc::new(iheartradio::IHeart)),
        "instagram" => Some(Arc::new(instagram::Instagram::default())),
        "lazypytts" => Some(Arc::new(lazypytts::LazyPyTts::new(&config))),
        "jiosaavn" => Some(Arc::new(jiosaavn::JioSaavn::new(&config))),
        "mixcloud" => Some(Arc::new(mixcloud::Mixcloud)),
        "monochrome" => Some(Arc::new(monochrome::Monochrome::new(&config))),
        "pipertts" => Some(Arc::new(pipertts::PiperTts::new(&config))),
        "rss" => Some(Arc::new(rss::Rss)),
        "pandora" => Some(Arc::new(pandora::Pandora::new(&config))),
        "yandexmusic" => Some(Arc::new(yandexmusic::YandexMusic::new(&config))),
        "qobuz" => Some(Arc::new(qobuz::Qobuz::new(&config))),
        "songlink" => Some(Arc::new(songlink::SongLink::new(&config))),
        "pinterest" => Some(Arc::new(pinterest::Pinterest)),
        "reddit" => Some(Arc::new(reddit::Reddit)),
        "shazam" => Some(Arc::new(shazam::Shazam::new(&config))),
        "telegram" => Some(Arc::new(telegram::Telegram)),
        "tiktok" => Some(Arc::new(tiktok::TikTok)),
        "tumblr" => Some(Arc::new(tumblr::Tumblr)),
        "bilibili" => Some(Arc::new(bilibili::Bilibili::new(&config))),
        "eternalbox" => Some(Arc::new(eternalbox::Eternalbox::new(&config))),
        "twitter" => Some(Arc::new(twitter::Twitter::default())),
        "vimeo" => Some(Arc::new(vimeo::Vimeo)),
        "vkmusic" => Some(Arc::new(vkmusic::VkMusic::new(&config))),
        "youtube" => Some(Arc::new(youtube::YouTube::new(&config))),
        "amazonmusic" => Some(Arc::new(amazonmusic::AmazonMusic::default())),
        "applemusic" => Some(Arc::new(applemusic::AppleMusic::new(&config))),
        "deezer" => Some(Arc::new(deezer::Deezer::new(&config))),
        "soundcloud" => Some(Arc::new(soundcloud::SoundCloud::new(&config))),
        "spotify" => Some(Arc::new(spotify::Spotify::new(&config))),
        "tidal" => Some(Arc::new(tidal::Tidal::new(&config))),
        "flowery" => Some(Arc::new(flowery::Flowery::new(&config))),
        _ => None,
    }
}

pub fn decode_component(text: &str) -> Result<String, String> {
    let malformed = || String::from("URI malformed");
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.bytes();
    while let Some(byte) = rest.next() {
        if byte != b'%' {
            bytes.push(byte);
            continue;
        }
        let digit = |byte: Option<u8>| byte.and_then(|b| char::from(b).to_digit(16)).ok_or_else(malformed);
        bytes.push((digit(rest.next())? * 16 + digit(rest.next())?) as u8);
    }
    String::from_utf8(bytes).map_err(|_| malformed())
}

pub fn lenient_base64(text: &str) -> Vec<u8> {
    let kept: String = text
        .chars()
        .take_while(|c| *c != '=')
        .filter_map(|c| match c {
            '-' => Some('+'),
            '_' => Some('/'),
            c => (c.is_ascii_alphanumeric() || c == '+' || c == '/').then_some(c),
        })
        .collect();
    let usable = kept.len() - usize::from(kept.len() % 4 == 1);
    let engine = GeneralPurpose::new(
        &STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    engine.decode(&kept[..usable]).unwrap_or_default()
}

fn without_brackets(title: &str) -> String {
    lazy_regex::regex_replace_all!(r"\s*[(\[][^)\]]*[)\]]", title, "").into_owned()
}

pub enum Lost {
    Nothing,
    Unsuitable,
    Failed(String),
}

pub fn exception(message: &str, severity: &str) -> Value {
    json!({"exception": {"message": message, "severity": severity}})
}

pub fn isrc_search(track: &TrackInfo, query: &str) -> String {
    track.isrc.as_deref().filter(|isrc| !isrc.is_empty()).map_or_else(|| query.to_owned(), |isrc| format!("\"{isrc}\""))
}

pub fn bare_search(track: &TrackInfo) -> String {
    let artist = track.author.split(',').next().unwrap_or_default();
    js::trim(&format!("{} {artist}", without_brackets(&track.title))).to_owned()
}

pub async fn find_copy(
    app: &App,
    track: &TrackInfo,
    searches: &[String],
    options: &matching::Options,
) -> Result<Value, Lost> {
    for (index, query) in searches.iter().enumerate() {
        if searches[..index].contains(query) {
            continue;
        }
        let result = app.sources.search_with_default(app, query).await;
        let tracks = found_tracks(&result);
        if !tracks.is_empty() {
            return matching::best(tracks, track, options).cloned().ok_or(Lost::Unsuitable);
        }
    }
    Err(Lost::Nothing)
}

pub async fn play_copy(app: &App, copy: &Value, new_track: Value, want: Want) -> Loaded {
    let stream = app.sources.track_url(app, &info_of(js::at(copy, "info")), want, false).await?;
    let mut result = Map::from_iter([(String::from("newTrack"), new_track)]);
    if let Value::Object(stream) = stream {
        result.extend(stream);
    }
    Ok(Value::Object(result))
}

pub async fn mirror(
    app: &App,
    track: &TrackInfo,
    searches: &[String],
    options: &matching::Options,
    want: Want,
) -> Result<Value, Lost> {
    let copy = find_copy(app, track, searches, options).await?;
    play_copy(app, &copy, json!({"info": js::at(&copy, "info")}), want).await.map_err(Lost::Failed)
}

impl Sources {
    async fn registry(&self, app: &App) -> &Registry {
        self.registry.get_or_init(|| load(app)).await
    }

    pub async fn run(&self, app: &App) {
        let registry = self.registry(app).await;
        join_all(registry.entries.iter().map(|entry| entry.source.upkeep(app))).await;
    }

    pub async fn youtube(&self, app: &App) -> Option<&youtube::YouTube> {
        self.registry(app).await.entries.iter().find_map(|entry| entry.source.as_youtube())
    }

    pub async fn songlink(&self, app: &App) -> Option<&songlink::SongLink> {
        self.registry(app).await.entries.iter().find_map(|entry| entry.source.as_songlink())
    }

    pub async fn spotify(&self, app: &App) -> Option<&spotify::Spotify> {
        self.registry(app).await.entries.iter().find_map(|entry| entry.source.as_spotify())
    }

    pub async fn resolve_on(&self, app: &App, name: &str, url: &str) -> Option<Loaded> {
        let registry = self.registry(app).await;
        let entry = &registry.entries[*registry.names.get(name)?];
        Some(entry.source.resolve(app, url).await)
    }

    pub async fn names(&self, app: &App) -> (Vec<String>, Vec<String>) {
        let registry = self.registry(app).await;
        (registry.names.keys().cloned().collect(), registry.terms.keys().cloned().collect())
    }

    pub async fn search_on(&self, app: &App, name: &str, query: &str, kind: &str) -> Loaded {
        match self.registry(app).await.entry(name) {
            Some(entry) => entry.source.search(app, query, name, kind).await,
            None => Err(format!("Source {name} not found or does not support search")),
        }
    }

    pub async fn has(&self, app: &App, name: &str) -> bool {
        app.plugins.has_source(place(app), name) || self.registry(app).await.names.contains_key(name)
    }

    async fn call(app: &App, name: &str, task: impl Future<Output = Loaded>) -> Loaded {
        let mut result = task.await;
        match &mut result {
            Ok(value) => {
                match load_type(value).to_owned().as_str() {
                    "search" => value["data"].as_array_mut().into_iter().flatten().for_each(add_user_data),
                    "track" | "episode" => add_user_data(&mut value["data"]),
                    "empty" | "error" => {}
                    _ => {
                        let tracks = value.get_mut("data").and_then(|data| data.get_mut("tracks"));
                        tracks.and_then(Value::as_array_mut).into_iter().flatten().for_each(add_user_data);
                    }
                }
                app.stats.source_result(name, load_type(value) != "error");
            }
            Err(_) => app.stats.source_result(name, false),
        }
        result
    }

    pub async fn search(&self, app: &App, term: &str, query: &str) -> Loaded {
        let registry = self.registry(app).await;
        let typed = query
            .split_once(':')
            .map(|(kind, rest)| (kind.to_lowercase(), rest))
            .filter(|(kind, _)| SEARCH_KINDS.contains(&kind.as_str()));
        let (kind, query) = typed.unwrap_or_else(|| (String::from("track"), query));
        let place = place(app);
        let own = registry.terms.get(term);
        if app.plugins.has_term(place, term) || (own.is_none() && app.plugins.has_source(place, term)) {
            return Self::call(app, term, app.plugins.search(place, term, query, &kind)).await;
        }
        let Some(entry) = own.or_else(|| registry.names.get(term)).map(|index| &registry.entries[*index]) else {
            return Err(format!("Source or search alias not found for: {term}"));
        };
        log!("debug", "Sources", "Searching on {} ({kind}) for: \"{query}\"", entry.name);
        app.plugins.hook(place, "onSearch", || json!([query, term, kind]));
        Self::call(app, &entry.name, entry.source.search(app, query, term, &kind)).await
    }

    pub async fn search_with_default(&self, app: &App, query: &str) -> Value {
        let configured = match app.setting("search.defaultSource") {
            Value::Array(list) => list.iter().map(js::to_text).collect(),
            other => vec![js::to_text(other)],
        };
        let is_isrc = regex_is_match!(r#"^"[A-Z]{2}[A-Z0-9]{3}[0-9]{7}"$"#, js::trim(query));
        let resolving = RESOLVING.try_with(Clone::clone).unwrap_or_default();
        let registry = self.registry(app).await;
        for source in configured {
            if is_isrc && (source == "youtube" || source == "ytmusic") {
                continue;
            }
            let index = registry.terms.get(&source).or_else(|| registry.names.get(&source));
            if index.is_some_and(|index| resolving.contains(&registry.entries[*index].name)) {
                continue;
            }
            match self.search(app, &source, query).await {
                Ok(result) if !found_tracks(&result).is_empty() => return result,
                Ok(_) => {}
                Err(reason) => log!("warn", "Sources", "Default source search failed for {source}: {reason}"),
            }
        }
        empty()
    }

    pub async fn unified_search(&self, app: &App, query: &str) -> Loaded {
        let names: Vec<String> =
            app.setting("search.unifiedSources").as_array().into_iter().flatten().map(js::to_text).collect();
        log!("debug", "Sources", "Performing unified search for \"{query}\" on [{}]", names.join(", "));
        let registry = self.registry(app).await;
        let searches = names.iter().map(|name| async move {
            let result = match registry.entry(name) {
                _ if app.plugins.has_source(place(app), name) => {
                    let given = [json!(query)];
                    Self::call(app, name, app.plugins.source(place(app), name, "search", &given)).await
                }
                Some(entry) => Self::call(app, name, entry.source.search(app, query, "", "track")).await,
                None => {
                    app.stats.source_result(name, false);
                    Err(format!("Source {name} not found or does not support search"))
                }
            };
            result.unwrap_or_else(|reason| {
                log!("warn", "Sources", "A source ({name}) failed during unified search: {reason}");
                Value::Null
            })
        });
        let tracks: Vec<Value> =
            join_all(searches).await.iter().flat_map(|result| found_tracks(result).to_vec()).collect();
        if tracks.is_empty() {
            return Ok(empty());
        }
        Ok(json!({
            "loadType": "playlist",
            "data": {
                "info": {"name": format!("Search results for: {query}"), "selectedTrack": -1},
                "pluginInfo": {},
                "tracks": tracks
            }
        }))
    }

    pub async fn resolve(&self, app: &App, url: &str) -> Loaded {
        let registry = self.registry(app).await;
        let place = place(app);
        let index = registry.patterns.iter().find(|pattern| pattern.regex.is_match(url)).map(|pattern| pattern.entry);
        let web = url.starts_with("https://") || url.starts_with("http://");
        let mut plugged = app.plugins.matching(place, url, true).await;
        if plugged.is_none() && index.is_none() {
            plugged = app.plugins.matching(place, url, false).await;
        }
        if let Some(name) = plugged {
            log!("debug", "Sources", "Resolving with {name} for: {url}");
            app.plugins.hook(place, "onResolve", || json!([url, name]));
            return Self::call(app, &name, app.plugins.source(place, &name, "resolve", &[json!(url)])).await;
        }
        let index = index.or_else(|| registry.names.get("http").copied().filter(|_| web));
        let Some(entry) = index.map(|index| &registry.entries[index]) else {
            log!("warn", "Sources", "No source found for URL: {url}");
            return Ok(failure("No source found for URL", "fault", Some("Unknown")));
        };
        log!("debug", "Sources", "Resolving with {} for: {url}", entry.name);
        app.plugins.hook(place, "onResolve", || json!([url, entry.name]));
        Self::call(app, &entry.name, entry.source.resolve(app, url)).await
    }

    pub fn track_url<'a>(
        &'a self,
        app: &'a App,
        track: &'a TrackInfo,
        want: Want,
        upscaling: bool,
    ) -> Task<'a, Loaded> {
        async move {
            let registry = self.registry(app).await;
            let name = &track.source_name;
            let place = place(app);
            let plugged = app.plugins.has_source(place, name);
            let entry = registry.entry(name);
            let own_name = match entry {
                _ if plugged => name.clone(),
                Some(entry) => entry.name.clone(),
                None => return Err(format!("Source {name} not found or does not support getTrackUrl")),
            };
            let mut resolving = RESOLVING.try_with(Clone::clone).unwrap_or_default();
            if !resolving.insert(own_name) {
                let message = format!("Circular track URL resolution detected for source {name}.");
                return Ok(exception(&message, "fault"));
            }
            let task = async {
                if !upscaling
                    && !want.refresh
                    && matches!(name.as_str(), "youtube" | "ytmusic")
                    && let Some(isrc) = track.isrc.as_deref().filter(|isrc| !isrc.is_empty())
                    && let Some(result) = self.upscale(app, registry, track, isrc).await
                {
                    return Ok(result);
                }
                match entry.filter(|_| !plugged) {
                    Some(entry) => entry.source.track_url(app, track, want).await,
                    None => {
                        let given = [plain_info(track), json!(want.itag), want.refresh.into(), want.unchecked.into()];
                        app.plugins.source(place, name, "getTrackUrl", &given).await
                    }
                }
            };
            RESOLVING.scope(resolving.clone(), task).await
        }
        .boxed()
    }

    async fn upscale(&self, app: &App, registry: &Registry, track: &TrackInfo, isrc: &str) -> Option<Value> {
        for name in HIGH_QUALITY {
            let resolving = RESOLVING.try_with(|names| names.contains(*name)).unwrap_or_default();
            if resolving || !registry.entries.iter().any(|entry| entry.name == *name) {
                continue;
            }
            let attempt = async {
                let result = self.search(app, name, isrc).await?;
                let Some(best) = matching::best(found_tracks(&result), track, &matching::Options::default()) else {
                    return Ok(None);
                };
                log!("info", "Sources", "ISRC Upscale: found match for {isrc} on {name}. Using high-quality source.");
                let info = info_of(js::at(best, "info"));
                self.track_url(app, &info, Want::default(), true).await.map(Some)
            };
            match attempt.await {
                Ok(Some(result)) => return Some(result),
                Ok(None) => {}
                Err::<_, String>(reason) => {
                    log!("debug", "Sources", "ISRC Upscale attempt failed for {name}: {reason}")
                }
            }
        }
        None
    }

    pub async fn ranged(&self, app: &App, name: &str, data: &Value) -> Result<Feed, String> {
        match self.registry(app).await.entry(name) {
            Some(entry) if !app.plugins.has_source(place(app), name) => entry.source.ranged(app, data).await,
            _ => streams::ranged(app, data).await,
        }
    }

    pub async fn load_stream(&self, app: &App, request: StreamRequest<'_>) -> Audio {
        let registry = self.registry(app).await;
        let name = &request.track.source_name;
        let place = place(app);
        if app.plugins.has_source(place, name) {
            let start = request.start;
            return app.plugins.audio(place, request).await.map(|stream| stream.starting_at(start));
        }
        let Some(entry) = registry.names.get(name).map(|index| &registry.entries[*index]) else {
            return Err(format!("Source {name} not found or does not support loadStream"));
        };
        entry.source.audio(app, request).await
    }

    pub async fn chapters(&self, app: &App, track: &TrackInfo) -> Vec<Value> {
        let registry = self.registry(app).await;
        let place = place(app);
        if app.plugins.has_source(place, &track.source_name) {
            let found = app.plugins.source(place, &track.source_name, "getChapters", &[plain_info(track)]).await;
            return found.ok().and_then(|found| found.as_array().cloned()).unwrap_or_default();
        }
        match registry.entry(&track.source_name) {
            Some(entry) => entry.source.chapters(app, track).await,
            None => Vec::new(),
        }
    }
}

const SETUP_RETRIES: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(3)];

async fn load(app: &App) -> Registry {
    let enabled: Vec<String> = app
        .setting("sources")
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, source)| js::truthy(js::at(source, "enabled")))
        .map(|(name, _)| name.to_lowercase())
        .collect();
    let setups: FuturesUnordered<_> = enabled
        .into_iter()
        .filter_map(|name| build(&name, app).map(|source| (name, source)))
        .map(|(name, source)| async move {
            let mut ready = source.setup(app).await;
            for pause in SETUP_RETRIES {
                if ready {
                    break;
                }
                log!("warn", "Sources", "{name} did not start. Trying again...");
                tokio::time::sleep(pause).await;
                ready = source.setup(app).await;
            }
            (name, source, ready)
        })
        .collect();

    let mut registry = Registry::default();
    let mut setups = std::pin::pin!(setups);
    while let Some((name, source, ready)) = setups.next().await {
        if !ready {
            continue;
        }
        let traits = source.traits();
        let index = registry.entries.len();
        registry.names.insert(name.clone(), index);
        for other in traits.other_names {
            registry.names.insert((*other).to_owned(), index);
        }
        for term in traits.search_terms {
            registry.terms.insert((*term).to_owned(), index);
        }
        let priority = traits.priority;
        registry.patterns.extend(traits.patterns.into_iter().map(|regex| Pattern { regex, entry: index, priority }));
        log!("info", "Sources", "Loaded source: {name}");
        registry.entries.push(Entry { name, source });
    }
    registry.patterns.sort_by_key(|pattern| std::cmp::Reverse(pattern.priority));
    registry
}
