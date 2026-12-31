use std::sync::Mutex;

use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures_iter, regex_is_match};
use serde_json::{Map, Value, json};
use url::form_urlencoded::Serializer;

use super::{Audio, Loaded, Source, Task, Traits, Want, empty, exception, found_tracks, info_of};
use crate::app::App;
use crate::hls::{self, Hls};
use crate::js;
use crate::log;
use crate::matching;
use crate::net::{Call, Payload, Proxy};
use crate::streams::{self, AudioStream, StreamRequest};
use crate::track::{self, TrackInfo};

static LINKS: Lazy<Vec<Regex>> = Lazy::new(|| {
    [
        r"(?i)vk\.(?:com|ru)/.*?[?&]z=audio_playlist(?P<owner>-?[0-9]+)_(?P<id>[0-9]+)(?:(?:%2F|_|/|(?:\?|&)access_hash=)(?P<hash>[a-z0-9]+))?",
        r"(?i)vk\.(?:com|ru)/(?:music/(?:playlist|album)/)(?P<owner>-?[0-9]+)_(?P<id>[0-9]+)(?:(?:%2F|_|/|(?:\?|&)access_hash=)(?P<hash>[a-z0-9]+))?",
        r"(?i)vk\.(?:com|ru)/audio(?P<owner>-?[0-9]+)_(?P<id>[0-9]+)(?:(?:%2F|_|/)(?P<hash>[a-z0-9]+))?",
        r"(?i)vk\.(?:com|ru)/artist/(?P<id>[^/?#\s&]+)",
        r"(?i)vk\.(?:com|ru)/audios(?P<id>-?[0-9]+)",
    ]
    .iter()
    .filter_map(|pattern| Regex::new(pattern).ok())
    .collect()
});
static AUDIO: Lazy<Regex> = lazy_regex!(r#"data-audio="([^"]+)""#);
const API: &str = "https://api.vk.com/method/";
const ALPHABET: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMN0PQRSTUVWXYZO123456789+/=";
const AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:146.0) Gecko/20100101 Firefox/146.0";
const MOBILE: &str =
    "KateMobileAndroid/56 lite-460 (Android 4.4.2; SDK 19; x86; unknown Android SDK built for x86; en)";
const TOKEN_KEY: &str = "vk_access_token";
const URL_MS: i64 = 1000 * 60 * 60 * 2;

#[derive(Default, Clone)]
struct Session {
    token: String,
    expiry: i64,
    user: i64,
    ready: bool,
}

pub struct VkMusic {
    cookie: String,
    configured: String,
    proxy: Option<Proxy>,
    session: Mutex<Session>,
}

fn filled(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

fn failed(message: &str) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": "fault"}})
}

fn playlist(name: &str, tracks: Vec<Value>) -> Value {
    let data = json!({"info": {"name": name, "selectedTrack": 0}, "tracks": tracks, "pluginInfo": {}});
    json!({"loadType": "playlist", "data": data})
}

struct Listed {
    id: String,
    author: Value,
    length: f64,
    title: Value,
    artwork: Option<String>,
    isrc: Option<String>,
    detail: Option<String>,
}

fn listed(item: Listed) -> Loaded {
    let info = json!({
        "identifier": item.id,
        "isSeekable": true,
        "author": item.author,
        "length": track::number(item.length),
        "isStream": false,
        "position": 0,
        "title": item.title,
        "uri": format!("https://vk.com/audio{}", item.id),
        "artworkUrl": item.artwork,
        "isrc": item.isrc,
        "sourceName": "vkmusic"
    });
    let encoded = track::encode(&info_of(&info), &[item.detail])?;
    Ok(json!({"encoded": encoded, "info": info, "pluginInfo": {}}))
}

fn build(item: &Value) -> Loaded {
    let text = |key: &str| item.get(key).map_or_else(|| String::from("undefined"), js::to_text);
    let album = &item["album"];
    let thumb = Some(&album["thumb"]).filter(|thumb| js::truthy(thumb)).unwrap_or(&album["images"][0]);
    let artwork = ["photo_1200", "photo_600", "photo_300", "url"].iter().find_map(|key| filled(&thumb[*key]));
    listed(Listed {
        id: format!("{}_{}", text("owner_id"), text("id")),
        author: item["artist"].clone(),
        length: item["duration"].as_f64().unwrap_or_default() * 1000.0,
        title: item["title"].clone(),
        artwork: artwork.map(str::to_owned),
        isrc: filled(js::at(item, "external_ids.isrc")).map(str::to_owned),
        detail: filled(&item["access_key"]).map(str::to_owned),
    })
}

fn build_all<'a>(items: impl IntoIterator<Item = &'a Value>) -> Result<Vec<Value>, String> {
    items.into_iter().map(build).collect()
}

fn from_meta(raw: &str) -> Result<Option<Value>, String> {
    let data: Value = serde_json::from_str(&raw.replace("&quot;", "\"")).map_err(|error| error.to_string())?;
    let Some(fields) = data.as_array().filter(|fields| fields.len() >= 6) else { return Ok(None) };
    let field = |index: usize| fields.get(index).unwrap_or(&Value::Null);
    let text = |index: usize, otherwise: &str| {
        let value = field(index);
        if js::truthy(value) { js::to_text(value) } else { otherwise.to_owned() }
    };
    let artwork = field(14).as_str().and_then(|list| list.split(',').next()).filter(|url| !url.is_empty());
    let seconds = if js::truthy(field(5)) { js::parse_number(&js::to_text(field(5))) } else { 0.0 };
    listed(Listed {
        id: format!("{}_{}", js::to_text(field(1)), js::to_text(field(0))),
        author: text(4, "Unknown Artist").into(),
        length: seconds * 1000.0,
        title: text(3, "Unknown Title").into(),
        artwork: artwork.map(str::to_owned),
        isrc: None,
        detail: Some(field(25)).filter(|value| js::truthy(value)).map(js::to_text),
    })
    .map(Some)
}

fn decode(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut held = 0_u32;
    let mut count = 0_u32;
    for c in text.chars() {
        let Some(value) = ALPHABET.find(c) else { continue };
        held = if !count.is_multiple_of(4) { held.wrapping_mul(64).wrapping_add(value as u32) } else { value as u32 };
        let position = count;
        count += 1;
        if !position.is_multiple_of(4) {
            out.push((held >> ((-2_i32 * count as i32) & 6)) as u8);
        }
    }
    out
}

fn unmask(url: &str, user: i64) -> Option<String> {
    if !url.contains("audio_api_unavailable") {
        return Some(url.to_owned());
    }
    let unchanged = || Some(url.to_owned());
    let Some(extra) = url.split("?extra=").nth(1) else { return unchanged() };
    let mut parts = extra.split('#');
    let (Some(first), Some(second)) = (parts.next(), parts.next()) else { return unchanged() };
    if first.is_empty() || second.is_empty() {
        return unchanged();
    }
    let second = decode(second);
    let mut mask: Vec<char> = decode(first).into_iter().map(char::from).collect();
    let Some(number) = second.split(|byte| *byte == 11).nth(1).filter(|number| !number.is_empty()) else {
        return unchanged();
    };
    let number: String = number.iter().copied().map(char::from).collect();
    let mut index = js::parse_int(&number).unwrap_or_default() as i32 ^ user as i32;
    let length = mask.len() as i64;
    let mut order = vec![0_i32; mask.len()];
    for n in (0..length).rev() {
        let mixed = (length.wrapping_mul(n + 1) as i32) ^ (i64::from(index) + n) as i32;
        index = (i64::from(mixed) % length) as i32;
        order[n as usize] = index;
    }
    for n in 1..mask.len() {
        let other = usize::try_from(order[mask.len() - 1 - n]).ok().filter(|other| *other < mask.len());
        if let Some(other) = other {
            mask.swap(n, other);
        }
    }
    Some(mask.into_iter().collect())
}

fn address(method: &str, params: &[(&str, String)], token: &str) -> String {
    let mut query = Serializer::new(String::new());
    query.extend_pairs(params.iter().map(|(name, value)| (*name, value.as_str())));
    query.append_pair("access_token", token).append_pair("v", "5.131");
    format!("{API}{method}?{}", query.finish())
}

impl VkMusic {
    pub fn new(config: &Value) -> Self {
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
        let configured = filled(&config["userToken"]).unwrap_or_default().to_owned();
        Self {
            cookie: filled(&config["userCookie"]).unwrap_or_default().to_owned(),
            session: Mutex::new(Session { token: configured.clone(), ..Session::default() }),
            configured,
            proxy,
        }
    }

    fn session(&self) -> Session {
        self.session.lock().map(|session| session.clone()).unwrap_or_default()
    }

    fn update(&self, change: impl FnOnce(&mut Session)) {
        if let Ok(mut session) = self.session.lock() {
            change(&mut session);
        }
    }

    async fn refresh(&self, app: &App) -> Result<(), String> {
        if self.cookie.is_empty() {
            return Err(String::from("No VK cookie provided for token refresh."));
        }
        let mut call = Call::new(http::Method::POST, "https://login.vk.ru/?act=web_token")
            .header("User-Agent", AGENT)
            .header("Referer", "https://vk.ru/")
            .header("Origin", "https://vk.ru")
            .header("Cookie", self.cookie.as_str())
            .header("Content-Type", "application/x-www-form-urlencoded")
            .plain()
            .http1()
            .via(self.proxy.clone());
        call.payload = Payload::Text(String::from("version=1&app_id=6287487"));
        let reply = app.net.request(&call).await?;
        let data = &reply.body["data"];
        if reply.failed() || reply.body["type"] != "okay" || !js::truthy(data) {
            let info = &reply.body["error_info"];
            let info = if js::truthy(info) { js::to_text(info) } else { reply.status.to_string() };
            return Err(format!("VK token refresh failed: {info}"));
        }
        let token = js::to_text(&data["access_token"]);
        let expiry = data["expires"].as_i64().unwrap_or_default().saturating_mul(1000);
        let user = data["user_id"].as_i64().unwrap_or_default();
        self.update(|session| *session = Session { token: token.clone(), expiry, user, ready: true });
        app.credentials.set(TOKEN_KEY, token.into(), expiry - js::now_ms());
        Ok(())
    }

    async fn ensure(&self, app: &App) -> Result<bool, String> {
        if !self.session().ready && !self.cookie.is_empty() {
            self.refresh(app).await?;
        }
        Ok(self.session().ready)
    }

    async fn api(&self, app: &App, method: &str, params: &[(&str, String)]) -> Loaded {
        let session = self.session();
        let stale = session.expiry != 0 && js::now_ms() >= session.expiry - 60_000;
        if !self.cookie.is_empty() && (session.token.is_empty() || stale) {
            self.refresh(app).await?;
        }
        let mut retries = 0;
        loop {
            let url = address(method, params, &self.session().token);
            let call = Call::get(url).header("User-Agent", MOBILE).via(self.proxy.clone());
            let reply = app.net.request(&call).await?;
            let problem = &reply.body["error"];
            if !reply.failed() && !js::truthy(problem) {
                return Ok(reply.body["response"].clone());
            }
            let expired = reply.status == 401 || problem["error_code"] == 5;
            if expired && !self.cookie.is_empty() && retries < 2 {
                retries += 1;
                self.refresh(app).await?;
                continue;
            }
            let message = filled(&problem["error_msg"]).map(str::to_owned).or(reply.error);
            return Err(message.unwrap_or_else(|| format!("HTTP {}", reply.status)));
        }
    }

    async fn find(&self, app: &App, query: &str) -> Loaded {
        if !self.ensure(app).await? {
            return Ok(json!({
                "loadType": "error",
                "exception": {"message": "VK authentication required.", "severity": "common"}
            }));
        }
        let limit = app.setting("search.maxResults").as_u64().filter(|limit| *limit > 0).unwrap_or(10);
        let params = [("q", query.to_owned()), ("count", limit.to_string()), ("extended", String::from("1"))];
        let search = async {
            let found = self.api(app, "audio.search", &params).await?;
            let tracks = build_all(found["items"].as_array().into_iter().flatten())?;
            Ok::<_, String>(if tracks.is_empty() { empty() } else { json!({"loadType": "search", "data": tracks}) })
        };
        search.await.or_else(|reason| Ok(failed(&reason)))
    }

    async fn recommend(&self, app: &App, query: &str) -> Loaded {
        self.ensure(app).await?;
        let mut audio = query.to_owned();
        if !regex_is_match!("^-?[0-9]+_[0-9]+$", query) {
            let found = self.find(app, query).await?;
            let Some(first) = found_tracks(&found).first() else { return Ok(empty()) };
            audio = filled(&first["info"]["identifier"]).unwrap_or(query).to_owned();
        }
        let params = [("target_audio", audio), ("count", String::from("20")), ("extended", String::from("1"))];
        let load = async {
            let found = self.api(app, "audio.getRecommendations", &params).await?;
            let tracks = build_all(found["items"].as_array().into_iter().flatten())?;
            Ok::<_, String>(if tracks.is_empty() { empty() } else { playlist("VK Recommendations", tracks) })
        };
        load.await.or_else(|reason| Ok(failed(&reason)))
    }

    async fn page(&self, app: &App, url: &str) -> Result<String, String> {
        let call = Call::get(url)
            .header("User-Agent", AGENT)
            .header("Cookie", self.cookie.as_str())
            .http1()
            .via(self.proxy.clone());
        let reply = app.net.request(&call).await?;
        if reply.status != 200 {
            return Err(format!("HTTP {}", reply.status));
        }
        Ok(match reply.body.as_str() {
            Some(text) => text.to_owned(),
            None => js::stringify(&reply.body),
        })
    }

    async fn scrape_list(&self, app: &App, url: &str) -> Loaded {
        let body = self.page(app, url).await?;
        let mut tracks = Vec::new();
        let mut blocks = 0;
        for found in regex_captures_iter!(r#"data-audio="([^"]+)""#, &body) {
            blocks += 1;
            if let Some(raw) = found.get(1) {
                tracks.extend(from_meta(raw.as_str())?);
            }
        }
        if blocks == 0 {
            return Err(String::from("No track data blocks found in page."));
        }
        Ok(playlist("VK Scraped Playlist", tracks))
    }

    async fn scrape_track(&self, app: &App, url: &str) -> Loaded {
        let body = self.page(app, url).await?;
        let found = AUDIO.captures(&body).and_then(|found| found.get(1));
        let raw = found.ok_or("Track data block not found.")?.as_str();
        let mut track = from_meta(raw)?;
        if let Some(held) = &track
            && held["info"]["artworkUrl"].is_null()
            && self.session().ready
        {
            let info = &held["info"];
            let query = format!("{} {}", js::to_text(&info["author"]), js::to_text(&info["title"]));
            track = self.healed(app, &query).await?.or(track);
        }
        Ok(track.map_or_else(empty, |track| json!({"loadType": "track", "data": track})))
    }

    async fn healed(&self, app: &App, query: &str) -> Result<Option<Value>, String> {
        let found = self.find(app, query).await?;
        let tracks = found_tracks(&found);
        let with_art = tracks.iter().find(|track| filled(&track["info"]["artworkUrl"]).is_some());
        Ok(with_art.or_else(|| tracks.first()).cloned())
    }

    async fn list(&self, app: &App, owner: &str, album: Option<&str>, key: Option<&str>, url: &str) -> Loaded {
        if self.ensure(app).await? {
            let limit = app.setting("playback.maxPlaylistLength").as_u64().filter(|n| *n > 0).unwrap_or(100);
            let mut params =
                vec![("owner_id", owner.to_owned()), ("extended", String::from("1")), ("count", limit.to_string())];
            params.extend(album.map(|album| ("album_id", album.to_owned())));
            params.extend(key.map(|key| ("access_key", key.to_owned())));
            let load = async {
                let found = self.api(app, "audio.get", &params).await?;
                build_all(found["items"].as_array().into_iter().flatten())
            };
            match load.await {
                Ok(tracks) if !tracks.is_empty() => return Ok(playlist("VK Playlist", tracks)),
                Ok(_) => {}
                Err(reason) => log!("debug", "VKMusic", "API playlist resolution failed: {reason}"),
            }
        }
        self.scrape_list(app, url).await.or_else(|reason| Ok(failed(&format!("Scraping failed: {reason}"))))
    }

    async fn one(&self, app: &App, audios: &str, url: &str) -> Loaded {
        if self.ensure(app).await? {
            let params = [("audios", audios.to_owned()), ("extended", String::from("1"))];
            let load = async {
                let found = self.api(app, "audio.getById", &params).await?;
                let first = &found[0];
                if !js::truthy(first) {
                    return Ok(None);
                }
                let mut track = build(first)?;
                if track["info"]["artworkUrl"].is_null() || !js::truthy(&first["url"]) {
                    let query = format!("{} {}", js::to_text(&first["artist"]), js::to_text(&first["title"]));
                    track = self.healed(app, &query).await?.unwrap_or(track);
                }
                Ok::<_, String>(Some(json!({"loadType": "track", "data": track})))
            };
            match load.await {
                Ok(Some(result)) => return Ok(result),
                Ok(None) => {}
                Err(reason) => log!("debug", "VKMusic", "API track resolution failed: {reason}"),
            }
        }
        self.scrape_track(app, url).await.or_else(|reason| Ok(failed(&format!("Scraping failed: {reason}"))))
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        let group = |index: usize| LINKS.get(index)?.captures(url);
        if let Some(found) = group(0).or_else(|| group(1))
            && let (Some(owner), Some(id)) = (found.name("owner"), found.name("id"))
        {
            let key = found.name("hash").map(|hash| hash.as_str());
            return self.list(app, owner.as_str(), Some(id.as_str()), key, url).await;
        }
        if let Some(found) = group(2)
            && let (Some(owner), Some(id)) = (found.name("owner"), found.name("id"))
        {
            let hash = found.name("hash").map(|hash| format!("_{}", hash.as_str())).unwrap_or_default();
            let audios = format!("{}_{}{hash}", owner.as_str(), id.as_str());
            return self.one(app, &audios, url).await;
        }
        if let Some(id) = group(4).and_then(|found| found.name("id").map(|id| id.as_str().to_owned())) {
            return self.list(app, &id, None, None, url).await;
        }
        Ok(empty())
    }

    fn open(&self, url: &str) -> Option<String> {
        if url.contains("audio_api_unavailable") { unmask(url, self.session().user) } else { Some(url.to_owned()) }
    }

    async fn direct(&self, app: &App, track: &TrackInfo) -> Option<String> {
        let id = &track.identifier;
        let params = [("audios", id.clone())];
        match self.api(app, "audio.getById", &params).await {
            Ok(found) => {
                if let Some(url) = filled(&found[0]["url"]) {
                    return self.open(url);
                }
            }
            Err(reason) => log!("debug", "VKMusic", "Stream API resolution failed: {reason}"),
        }
        let params = [("q", format!("{} {}", track.author, track.title)), ("count", String::from("10"))];
        let found = self.api(app, "audio.search", &params).await.ok()?;
        let items = found["items"].as_array()?;
        let same = |item: &&Value| format!("{}_{}", js::to_text(&item["owner_id"]), js::to_text(&item["id"])) == *id;
        let chosen = items.iter().find(same).or_else(|| items.first())?;
        self.open(filled(&chosen["url"])?)
    }

    async fn stream(&self, app: &App, track: &TrackInfo, refresh: bool) -> Loaded {
        let key = format!("vkmusic:{}", track.identifier);
        if !refresh && let Some(cached) = app.track_cache.get(&key) {
            return Ok(cached);
        }
        let url = if self.ensure(app).await? { self.direct(app, track).await } else { None };
        if let Some(url) = url.filter(|url| url.starts_with("http") || url.contains(".m3u8")) {
            let playlist = url.contains(".m3u8");
            let result = json!({
                "url": url,
                "protocol": if playlist { "hls" } else { "https" },
                "format": if playlist { "mpegts" } else { "mp3" }
            });
            app.track_cache.set(&key, result.clone(), URL_MS);
            return Ok(result);
        }
        let found = app.sources.search_with_default(app, &format!("{} {}", track.title, track.author)).await;
        if let Some(best) = matching::best(found_tracks(&found), track, &matching::Options::default()) {
            let stream = app.sources.track_url(app, &info_of(&best["info"]), Want::default(), false).await?;
            let mut result = Map::from_iter([(String::from("newTrack"), json!({"info": best["info"]}))]);
            if let Value::Object(stream) = stream {
                result.extend(stream);
            }
            return Ok(result.into());
        }
        Ok(exception("VK stream not found.", "fault"))
    }
}

impl Source for VkMusic {
    fn traits(&self) -> Traits {
        Traits { search_terms: &["vksearch", "vkrec"], patterns: LINKS.clone(), priority: 80, ..Traits::default() }
    }

    fn setup<'a>(&'a self, app: &'a App) -> Task<'a, bool> {
        async move {
            if let Some(cached) = app.credentials.get(TOKEN_KEY).as_ref().and_then(filled) {
                let token = cached.to_owned();
                self.update(|session| {
                    session.token = token;
                    session.ready = true;
                });
                return true;
            }
            if self.configured.is_empty() && self.cookie.is_empty() {
                return true;
            }
            let login = async {
                if self.configured.is_empty() {
                    self.refresh(app).await?;
                }
                self.api(app, "users.get", &[]).await
            };
            match login.await {
                Ok(found) if js::truthy(&found[0]) => {
                    let user = found[0]["id"].as_i64().unwrap_or_default();
                    self.update(|session| {
                        session.user = user;
                        session.ready = true;
                    });
                    log!("info", "VKMusic", "Logged into VK as: {} ({user})", js::to_text(&found[0]["first_name"]));
                }
                Ok(_) => {}
                Err(reason) => log!("warn", "VKMusic", "Initial VK authentication failed: {reason}"),
            }
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move { if term == "vkrec" { self.recommend(app, query).await } else { self.find(app, query).await } }
            .boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move { self.load(app, url).await }.boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let mut call = Call::get(request.url)
                .header("User-Agent", AGENT)
                .header("Cookie", self.cookie.as_str())
                .header("Referer", "https://vk.com/")
                .header("Origin", "https://vk.com")
                .via(self.proxy.clone())
                .http1();
            if request.protocol != "hls" {
                return Ok(streams::fetch(app, call, streams::any).await?.typed("mp3"));
            }
            let hls = Hls {
                url: request.url.to_owned(),
                headers: std::mem::take(&mut call.headers),
                proxy: call.proxy,
                segmented: false,
                start: request.start,
                rewrite: None,
            };
            Ok(AudioStream::new(hls::open(app, hls), Some(String::from("mpegts"))))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, want: Want) -> Task<'a, Loaded> {
        async move { self.stream(app, track, want.refresh).await }.boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masked_links_open_like_the_original() {
        assert_eq!(
            unmask(
                "https://vk.com/mp3/audio_api_unavailable.mp3?extra=AfLKsuVZvNbLsdvMrtqXDhrPywvZmNnHmJLJq2TYDNaYmdqWBdaUmJiWmdqWmJaUmJaWmdqWmJaUmJaWmdqWmJaUmG#AqS5ndu",
                12345
            ),
            Some(String::from("h0c0sC4ftVli\u{f3}2HI2t22200pe90p5.2020k04000K2400.4Ya0.s0222e0dEvr1a40."))
        );
        assert_eq!(unmask("https://plain.test/a.mp3", 1), Some(String::from("https://plain.test/a.mp3")));
    }
}
