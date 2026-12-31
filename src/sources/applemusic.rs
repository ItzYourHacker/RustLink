use std::sync::RwLock;

use futures_util::FutureExt;
use lazy_regex::{Regex, regex, regex_captures};
use serde_json::{Map, Value, json};

use super::{
    Loaded, Lost, Source, Task, Traits, Want, bare_search, empty, exception, failure, isrc_search, mirror, track_of,
};
use crate::app::App;
use crate::js;
use crate::matching::Options;
use crate::net::Call;
use crate::track::TrackInfo;

const TOKEN_KEY: &str = "apple_media_api_token";
const PAGE: u64 = 300;

#[derive(Clone)]
struct Token {
    text: String,
    until: Option<i64>,
}

pub struct AppleMusic {
    configured: Option<String>,
    country: String,
    playlist_pages: u64,
    album_pages: u64,
    allow_explicit: bool,
    token: RwLock<Option<Token>>,
}

impl Token {
    fn new(text: &str) -> Self {
        let payload = text.split('.').nth(1).unwrap_or_default();
        let claims: Option<Value> = serde_json::from_slice(&crate::track::base64_bytes(payload)).ok();
        let until = claims.and_then(|claims| js::at(&claims, "exp").as_f64()).filter(|exp| *exp != 0.0);
        Self { text: text.to_owned(), until: until.map(|seconds| (seconds * 1000.0) as i64) }
    }

    fn is_valid(&self) -> bool {
        self.until.is_none_or(|until| js::now_ms() < until - 10_000)
    }
}

fn text_or<'a>(value: &'a Value, fallback: &'a str) -> &'a str {
    value.as_str().filter(|text| !text.is_empty()).unwrap_or(fallback)
}

fn artwork(value: &Value) -> Option<String> {
    let url = js::at(value, "url").as_str().filter(|url| !url.is_empty())?;
    let size = |name: &str| js::to_text(js::at(value, name));
    Some(url.replacen("{w}", &size("width"), 1).replacen("{h}", &size("height"), 1))
}

fn video(attributes: &Value) -> Option<String> {
    const NAMES: &[&str] = &[
        "motionDetailSquare",
        "motionDetailTall",
        "motionSquareVideo1x1",
        "motionArtistFullscreen16x9",
        "motionArtistSquare1x1",
        "motionArtistSquare",
        "motionArtistFullscreen",
    ];
    let videos = js::at(attributes, "editorialVideo");
    NAMES
        .iter()
        .find_map(|name| js::at(js::at(videos, name), "video").as_str().filter(|url| !url.is_empty()))
        .map(str::to_owned)
}

fn track(item: &Value, cover: Option<&str>, clip: Option<&str>) -> Result<Option<Value>, String> {
    let attributes = js::at(item, "attributes");
    if !js::truthy(attributes) {
        return Ok(None);
    }
    let explicit = js::at(attributes, "contentRating") == "explicit";
    let uri = js::at(attributes, "url").as_str().filter(|url| !url.is_empty()).map_or_else(String::new, |url| {
        format!("{url}{}explicit={explicit}", if url.contains('?') { '&' } else { '?' })
    });
    let length = js::at(attributes, "durationInMillis");
    let isrc = js::at(attributes, "isrc");
    let info = json!({
        "identifier": js::at(item, "id"),
        "isSeekable": true,
        "author": text_or(js::at(attributes, "artistName"), "Unknown"),
        "length": if js::truthy(length) { length.clone() } else { 0.into() },
        "isStream": false,
        "position": 0,
        "title": text_or(js::at(attributes, "name"), "Unknown"),
        "uri": uri,
        "artworkUrl": cover.map(str::to_owned).or_else(|| artwork(js::at(attributes, "artwork"))),
        "isrc": if js::truthy(isrc) { isrc.clone() } else { Value::Null },
        "sourceName": "applemusic"
    });
    let mut plugin = Map::new();
    for (name, path) in [("albumName", "albumName"), ("previewUrl", "previews.0.url")] {
        let value = js::at(attributes, path);
        if !value.is_null() {
            plugin.insert(name.to_owned(), value.clone());
        }
    }
    plugin.insert(String::from("hlsVideoUrl"), clip.map(str::to_owned).or_else(|| video(attributes)).into());
    track_of(info, Value::Object(plugin)).map(Some)
}

fn collection(item: &Value, kind: &str) -> Loaded {
    let attributes = js::at(item, "attributes");
    let author = text_or(js::at(attributes, "artistName"), text_or(js::at(attributes, "curatorName"), "Apple Music"));
    let info = json!({
        "identifier": js::at(item, "id"),
        "isSeekable": kind != "artist",
        "author": author,
        "length": 0,
        "isStream": false,
        "position": 0,
        "title": text_or(js::at(attributes, "name"), "Unknown"),
        "uri": text_or(js::at(attributes, "url"), ""),
        "artworkUrl": artwork(js::at(attributes, "artwork")),
        "isrc": null,
        "sourceName": "applemusic"
    });
    let mut plugin = json!({"type": kind});
    let count = js::at(attributes, "trackCount");
    if !count.is_null() {
        plugin["trackCount"] = count.clone();
    }
    track_of(info, plugin)
}

fn tracks(items: &Value, cover: Option<&str>, clip: Option<&str>) -> Result<Vec<Value>, String> {
    let built = items.as_array().into_iter().flatten().map(|item| track(item, cover, clip));
    built.filter_map(Result::transpose).collect()
}

impl AppleMusic {
    pub fn new(config: &Value) -> Self {
        let pages = |name: &str| js::at(config, name).as_u64().unwrap_or_default();
        Self {
            configured: js::at(config, "mediaApiToken")
                .as_str()
                .filter(|token| !token.is_empty() && *token != "token_here")
                .map(str::to_owned),
            country: text_or(js::at(config, "market"), "US").to_owned(),
            playlist_pages: pages("playlistLoadLimit"),
            album_pages: pages("albumLoadLimit"),
            allow_explicit: js::at(config, "allowExplicit").as_bool().unwrap_or(true),
            token: RwLock::new(None),
        }
    }

    fn current(&self) -> Option<String> {
        self.token.read().ok()?.as_ref().filter(|token| token.is_valid()).map(|token| token.text.clone())
    }

    fn keep(&self, app: &App, token: Token, store: bool) {
        if store {
            let lifetime = token.until.unwrap_or_default() - js::now_ms();
            app.credentials.set(TOKEN_KEY, token.text.clone().into(), lifetime);
        }
        if let Ok(mut current) = self.token.write() {
            *current = Some(token);
        }
    }

    async fn ready(&self, app: &App) -> bool {
        if self.current().is_some() {
            return true;
        }
        let cached = app.credentials.get(TOKEN_KEY);
        if let Some(token) = cached.as_ref().and_then(Value::as_str).map(Token::new).filter(Token::is_valid) {
            self.keep(app, token, false);
            return true;
        }
        if let Some(token) = self.configured.as_deref().map(Token::new).filter(Token::is_valid) {
            self.keep(app, token, true);
            return true;
        }
        match self.fetch_token(app).await {
            Some(token) => {
                self.keep(app, Token::new(&token), true);
                true
            }
            None => false,
        }
    }

    async fn fetch_token(&self, app: &App) -> Option<String> {
        let page = app.net.request(&Call::get("https://music.apple.com/us/browse").http1()).await.ok()?;
        if page.status != 200 {
            return None;
        }
        let (_, path) = regex_captures!(r#"<script\s+type="module"\s+crossorigin\s+src="([^"]+)""#, page.text())?;
        let script = app.net.request(&Call::get(format!("https://music.apple.com{path}")).http1()).await.ok()?;
        if script.status != 200 {
            return None;
        }
        let token = regex_captures!(r"ey[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+", script.text())?;
        Some(token.to_owned())
    }

    async fn api(&self, app: &App, path: &str) -> Loaded {
        const REFUSALS: usize = 3;
        for _ in 0..REFUSALS {
            if !self.ready(app).await {
                return Err(String::from("Apple Music token unavailable"));
            }
            let call = Call::get(format!("https://amp-api.music.apple.com/v1{path}"))
                .header("Authorization", format!("Bearer {}", self.current().unwrap_or_default()))
                .header("Accept", "application/json")
                .header("Origin", "https://music.apple.com")
                .http1();
            let reply = app.net.request(&call).await?;
            match reply.status {
                401 => {
                    if let Ok(mut token) = self.token.write() {
                        *token = None;
                    }
                    app.credentials.remove(TOKEN_KEY);
                }
                429 => return Err(String::from("Apple Music: too many requests")),
                200..=299 => return Ok(reply.body),
                _ => return Ok(Value::Null),
            }
        }
        Err(String::from("Apple Music token unavailable"))
    }

    async fn pages(&self, app: &App, parent: &Value, path: &str) -> Result<Vec<Value>, String> {
        let listed = js::at(parent, "relationships.tracks.data");
        let count = listed.as_array().map_or(0, Vec::len) as u64;
        let total =
            js::at(parent, "relationships.tracks.meta.total").as_u64().filter(|total| *total > 0).unwrap_or(count);
        let pages = total.div_ceil(PAGE);
        let most = if js::at(parent, "type") == "albums" { self.album_pages } else { self.playlist_pages };
        let pages = if most > 0 { pages.min(most) } else { pages };
        let cover = artwork(js::at(parent, "attributes.artwork"));
        let clip = video(js::at(parent, "attributes"));
        let mut results = tracks(listed, cover.as_deref(), clip.as_deref())?;
        for page in 1..pages {
            let separator = if path.contains('?') { '&' } else { '?' };
            let more = self.api(app, &format!("{path}{separator}limit={PAGE}&offset={}", page * PAGE)).await?;
            results.extend(tracks(js::at(&more, "data"), cover.as_deref(), clip.as_deref())?);
        }
        Ok(results)
    }

    async fn list(&self, app: &App, kind: &str, id: &str, country: &str) -> Loaded {
        let extend = if kind == "album" { "artistUrl,editorialVideo" } else { "editorialVideo" };
        let base = format!("/catalog/{country}/{kind}s/{id}");
        let data = self.api(app, &format!("{base}?extend={extend}")).await?;
        let parent = js::at(&data, "data.0");
        if !js::truthy(parent) {
            return Ok(empty());
        }
        let name = js::at(parent, "attributes.name");
        let (name, tracks) = match kind {
            "album" => {
                (text_or(name, "Unknown Album").to_owned(), self.pages(app, parent, &format!("{base}/tracks")).await?)
            }
            "playlist" => {
                let path = format!("{base}/tracks?extend=artistUrl");
                (text_or(name, "Unknown Playlist").to_owned(), self.pages(app, parent, &path).await?)
            }
            _ => {
                let songs = self.api(app, &format!("{base}/view/top-songs")).await?;
                let name = if name.is_null() { String::from("undefined") } else { js::to_text(name) };
                (format!("{name}'s Top Tracks"), tracks(js::at(&songs, "data"), None, None)?)
            }
        };
        Ok(json!({
            "loadType": kind,
            "data": {"info": {"name": name, "selectedTrack": 0}, "tracks": tracks, "pluginInfo": {}}
        }))
    }

    async fn song(&self, app: &App, id: &str, country: &str) -> Loaded {
        let path = format!("/catalog/{country}/songs/{id}?extend=artistUrl,editorialVideo&include=albums");
        let data = self.api(app, &path).await?;
        Ok(match track(js::at(&data, "data.0"), None, None)? {
            Some(track) => json!({"loadType": "track", "data": track}),
            None => empty(),
        })
    }

    async fn find(&self, app: &App, query: &str, kind: &str) -> Loaded {
        let limit = app.setting("search.maxResults").as_u64().filter(|limit| *limit > 0).unwrap_or(10);
        let api_kind = match kind {
            "album" => "albums",
            "playlist" => "playlists",
            "artist" => "artists",
            _ => "songs",
        };
        let term = js::encode_uri_component(query);
        let path = format!(
            "/catalog/{}/search?term={term}&limit={limit}&types={api_kind}&extend=artistUrl,editorialVideo",
            self.country
        );
        let data = self.api(app, &path).await?;
        let items = js::at(js::at(js::at(&data, "results"), api_kind), "data");
        if items.as_array().is_none_or(Vec::is_empty) {
            return Ok(empty());
        }
        let results = if kind == "track" {
            tracks(items, None, None)?
        } else {
            items.as_array().into_iter().flatten().map(|item| collection(item, kind)).collect::<Result<_, _>>()?
        };
        Ok(json!({"loadType": "search", "data": results}))
    }
}

fn pattern() -> &'static Regex {
    regex!(
        r"https?://(?:www\.)?music\.apple\.com/([a-z]{2})?/?(album|playlist|artist|song)/[^/]+/([a-zA-Z0-9\-.]+)(?:\?i=([0-9]+))?"
    )
}

fn caught(result: Loaded) -> Loaded {
    result.or_else(|reason| Ok(failure(&reason, "fault", None)))
}

impl Source for AppleMusic {
    fn traits(&self) -> Traits {
        Traits { search_terms: &["amsearch"], patterns: vec![pattern().clone()], priority: 95, ..Traits::default() }
    }

    fn setup<'a>(&'a self, app: &'a App) -> Task<'a, bool> {
        self.ready(app).boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, _term: &'a str, kind: &'a str) -> Task<'a, Loaded> {
        async move { caught(self.find(app, query, kind).await) }.boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            let Some(found) = pattern().captures(url) else { return Ok(empty()) };
            let part = |index: usize| found.get(index).map(|part| part.as_str());
            let country = part(1).map_or_else(|| self.country.clone(), str::to_uppercase);
            let id = part(3).unwrap_or_default();
            caught(match (part(2), part(4)) {
                (Some("song"), song) => self.song(app, song.unwrap_or(id), &country).await,
                (Some("album"), Some(song)) => self.song(app, song, &country).await,
                (Some(kind), _) => self.list(app, kind, id, &country).await,
                (None, _) => Ok(empty()),
            })
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move {
            let mut query = format!("{} {}", track.title, track.author);
            if track.uri.as_ref().is_some_and(|uri| uri.contains("explicit=true")) {
                query.push_str(if self.allow_explicit { " official video" } else { " clean version" });
            }
            let options = Options { allow_explicit: self.allow_explicit, ..Options::default() };
            let searches = [isrc_search(track, &query), query, bare_search(track)];
            match mirror(app, track, &searches, &options, Want::default()).await {
                Ok(stream) => Ok(stream),
                Err(Lost::Failed(reason)) => Err(reason),
                Err(_) => Ok(exception("No suitable match found.", "fault")),
            }
        }
        .boxed()
    }
}
