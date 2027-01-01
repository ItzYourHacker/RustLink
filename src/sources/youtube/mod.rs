pub mod cipher;
mod clients;
mod holo;
mod live_chat;
pub mod oauth;
mod parse;
pub mod proof;
mod proto;
mod proxies;
mod sabr;
mod stream;
mod streaming;
mod ump;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use futures_util::FutureExt;
use lazy_regex::{Regex, regex, regex_captures, regex_is_match};
use serde_json::{Map, Value, json};
use url::form_urlencoded::parse as parse_query;

use self::cipher::Cipher;
use self::clients::{CLIENTS, Client, Search, Viewer, find};
use self::oauth::OAuth;
use self::parse::{UrlKind, build_track, filled, first, list_parameter, url_kind, video_id, video_parameter};
use self::proxies::{Proxies, Snapshot};
use super::{Audio, Loaded, Source, Task, Traits, Want, empty, failure, found_tracks, info_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::matching;
use crate::net::{Call, Reply, parse_json};
use crate::streams::StreamRequest;
use crate::track::TrackInfo;

const LIMITED: &str = "try again later";
const API: &str = "https://youtubei.googleapis.com";
const MUSIC: &str = "https://music.youtube.com";
const HOUR: Duration = Duration::from_secs(60 * 60);
const TIMESTAMP_RESET: Duration = Duration::from_secs(12 * 60 * 60);
const FAILING_RESET: Duration = Duration::from_secs(10 * 60);
const URL_LIFETIME_MS: i64 = 5 * 60 * 60 * 1000;
const SCRIPT_KEY: &str = "yt_player_script_url";
const NOT_MIRRORS: &[&str] = &[
    "amazonmusic",
    "anghami",
    "applemusic",
    "eternalbox",
    "flowery",
    "genius",
    "google-tts",
    "http",
    "instagram",
    "kwai",
    "lastfm",
    "lazypytts",
    "letrasmus",
    "local",
    "pandora",
    "pinterest",
    "pipertts",
    "reddit",
    "rss",
    "shazam",
    "songlink",
    "spotify",
    "telegram",
    "tidal",
    "twitch",
    "tumblr",
    "twitter",
    "vimeo",
    "youtube",
    "ytmusic",
];
const MIRRORS: &[&str] = &[
    "soundcloud",
    "deezer",
    "jiosaavn",
    "qobuz",
    "gaana",
    "vkmusic",
    "yandexmusic",
    "audiomack",
    "bandcamp",
    "audius",
    "mixcloud",
    "bilibili",
    "bluesky",
    "nicovideo",
];

pub struct YouTube {
    config: Value,
    proxies: Arc<Proxies>,
    oauth: OAuth,
    changed: Mutex<Settings>,
    cipher: Cipher,
    visitor: RwLock<Option<String>>,
    failing: Mutex<HashMap<String, HashSet<&'static str>>>,
    mirroring: Mutex<HashSet<String>>,
    bandwidth: Mutex<f64>,
}

#[derive(Default)]
pub struct Settings {
    pub refresh_token: Option<String>,
    pub visitor: Option<String>,
}

fn names(value: &Value) -> Vec<String> {
    value.as_array().into_iter().flatten().map(js::to_text).collect()
}

fn upstream(message: &str) -> Value {
    failure(message, "common", Some("Upstream"))
}

fn has_type(result: &Value, types: &[&str]) -> bool {
    js::at(result, "loadType").as_str().is_some_and(|kind| types.contains(&kind))
}

fn visitor_in(value: &Value) -> Option<&str> {
    match value {
        Value::String(text) => regex_is_match!("^Cg[A-Za-z0-9+/=_%-]{100,}$", text).then_some(text.as_str()),
        Value::Array(items) => items.iter().find_map(visitor_in),
        _ => None,
    }
}

fn all_failed(message: &str, cause: &str, errors: &[Value]) -> Value {
    json!({
        "loadType": "error",
        "exception": {"message": message, "severity": "fault", "cause": cause, "errors": errors}
    })
}

impl YouTube {
    pub fn new(config: &Value) -> Self {
        let proxies = Arc::new(Proxies::new(js::at(config, "proxies")));
        Self {
            cipher: Cipher::new(config, Arc::clone(&proxies)),
            proxies,
            oauth: OAuth::new(config),
            changed: Mutex::default(),
            visitor: RwLock::new(None),
            failing: Mutex::default(),
            mirroring: Mutex::default(),
            bandwidth: Mutex::default(),
            config: config.clone(),
        }
    }

    fn viewer(&self, app: &App, playing: bool) -> Viewer {
        if !playing && app.has_source_worker() {
            return Viewer::default();
        }
        Viewer { visitor: self.visitor.read().ok().and_then(|visitor| visitor.clone()) }
    }

    pub fn live_settings(&self, changed_only: bool) -> Settings {
        let filled = |text: Option<String>| text.filter(|text| !text.is_empty());
        if changed_only {
            let changed = self.changed.lock().map(|changed| (changed.refresh_token.clone(), changed.visitor.clone()));
            let (refresh_token, visitor) = changed.unwrap_or_default();
            return Settings { refresh_token, visitor };
        }
        let visitor = self.visitor.read().ok().and_then(|visitor| visitor.clone());
        Settings { refresh_token: filled(self.oauth.first_token()), visitor: filled(visitor) }
    }

    pub async fn change_settings(&self, refresh_token: Option<&str>, visitor: Option<&str>) {
        if let Ok(mut changed) = self.changed.lock() {
            changed.refresh_token = refresh_token.map(str::to_owned).or(changed.refresh_token.take());
            changed.visitor = visitor.map(str::to_owned).or(changed.visitor.take());
        }
        if let Some(token) = refresh_token {
            self.oauth.replace(token).await;
            log!("info", "YouTube", "Local refresh token updated.");
        }
        if let Some(visitor) = visitor {
            self.set_visitor(visitor);
            log!("info", "YouTube", "Local visitor data updated.");
        }
    }

    async fn find_chapters(&self, app: &App, track: &TrackInfo) -> Result<Vec<Value>, String> {
        let Some(client) = clients::find("Web") else { return Ok(Vec::new()) };
        let body = json!({"context": client.context(&self.viewer(app, false)), "query": track.identifier});
        let proxy = self.proxies.pick();
        let call = Call::post("https://www.youtube.com/youtubei/v1/search", body)
            .header("User-Agent", client.agent)
            .plain()
            .via(proxy.as_ref().map(Snapshot::proxy));
        let reply = app.net.request(&call).await?;
        if reply.failed() {
            let reason = reply.error.unwrap_or_else(|| reply.status.to_string());
            return Err(format!("Search failed for chapters: {reason}"));
        }
        Ok(parse::chapters(&reply.body, track))
    }

    pub fn set_visitor(&self, visitor: &str) {
        if let Ok(mut current) = self.visitor.write() {
            *current = Some(visitor.to_owned());
        }
    }

    pub async fn refresh_visitor(&self, app: &App) {
        let stored_script = app.credentials.get(SCRIPT_KEY).as_ref().and_then(filled).map(str::to_owned);
        if let Some(script) = &stored_script {
            self.cipher.use_script(script);
            log!("debug", "YouTube", "Player script URL loaded from cache.");
        }
        let call = Call::get(format!("{MUSIC}/sw.js_data")).http1();
        match app.net.bytes(&call).await {
            Ok((reply, bytes)) if !reply.failed() => {
                let text = String::from_utf8_lossy(&bytes);
                let json = text.split_once('\n').map_or(text.as_ref(), |(_, rest)| rest);
                match parse_json(json) {
                    Ok(value) => {
                        if let Some(visitor) = visitor_in(&value) {
                            log!(
                                "debug",
                                "YouTube",
                                "visitorData obtained from sw.js_data endpoint (len={})",
                                visitor.len()
                            );
                            self.set_visitor(visitor);
                            return;
                        }
                    }
                    Err(reason) => log!("debug", "YouTube", "sw.js_data endpoint failed: {reason}"),
                }
            }
            Ok(_) => {}
            Err(reason) => log!("debug", "YouTube", "sw.js_data endpoint failed: {reason}"),
        }
        if let Err(reason) = self.visitor_from_pages(app, stored_script.is_some()).await {
            log!("error", "YouTube", "Error fetching visitor data: {reason}");
        }
    }

    async fn visitor_from_pages(&self, app: &App, has_script: bool) -> Result<(), String> {
        let cookie = "YSC=LUAfwHpna4E; VISITOR_INFO1_LIVE=Zuih2uZbq3I;";
        let page = app.net.request(&Call::get("https://www.youtube.com/embed").header("Cookie", cookie)).await?;
        let mut found = false;
        if page.failed() {
            let reason = page.error.clone().unwrap_or_else(|| format!("Status {}", page.status));
            log!("warn", "YouTube", "Embed request failed: {reason}");
        } else {
            if let Some((_, visitor)) = regex_captures!(r#""VISITOR_DATA":"([^"]+)""#, page.text()) {
                self.set_visitor(visitor);
                found = true;
                log!("debug", "YouTube", "visitorData refreshed from embed.");
            }
            if !has_script && let Some((_, path)) = regex_captures!(r#""jsUrl":"([^"]+)""#, page.text()) {
                let script = cipher::english_script(path);
                app.credentials.set(SCRIPT_KEY, script.clone().into(), 12 * 60 * 60 * 1000);
                log!("debug", "YouTube", "Player script URL: {script}");
                self.cipher.use_script(&script);
            }
        }
        if found {
            return Ok(());
        }
        let context = json!({
            "client": {
                "screenDensityFloat": 1,
                "screenHeightPoints": 1080,
                "screenPixelDensity": 1,
                "screenWidthPoints": 1920,
                "hl": "en",
                "gl": "US",
                "visitorData": self.visitor.read().ok().and_then(|visitor| visitor.clone())
            }
        });
        let guide = Call::post("https://www.youtube.com/youtubei/v1/guide", json!({"context": context})).plain();
        let guide = app.net.request(&guide).await?;
        match filled(js::at(&guide.body, "responseContext.visitorData")).filter(|_| !guide.failed()) {
            Some(visitor) => {
                self.set_visitor(visitor);
                log!("debug", "YouTube", "visitorData refreshed via guide.");
            }
            None => log!("warn", "YouTube", "Failed to refresh visitorData via guide."),
        }
        Ok(())
    }

    async fn load_player_script(&self, app: &App) {
        const ATTEMPTS: u64 = 3;
        for attempt in 1..=ATTEMPTS {
            let Err(reason) = self.cipher.script(app).await else { return };
            log!("warn", "YouTube", "Player script load failed (attempt {attempt}/{ATTEMPTS}): {reason}");
            if attempt == ATTEMPTS {
                log!("warn", "YouTube", "Continuing without a cached player script; it will be fetched lazily.");
                return;
            }
            tokio::time::sleep(Duration::from_secs(attempt)).await;
        }
    }

    async fn sign_in_headers(&self, app: &App, client: &Client) -> Vec<(String, String)> {
        if !client.signs_in {
            return Vec::new();
        }
        match self.oauth.access_token(app).await {
            Some(token) => {
                log!("debug", client.label, "Successfully acquired access token for authentication.");
                vec![(String::from("Authorization"), format!("Bearer {token}"))]
            }
            None => {
                log!("debug", client.label, "No access token available. Proceeding without authentication.");
                Vec::new()
            }
        }
    }

    async fn host_flags(&self, app: &App, id: &str) -> Option<String> {
        const CATEGORY: &str = "fetchEncryptedHostFlags";
        let agent = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
        let call = Call::get(format!("https://www.youtube.com/embed/{id}"))
            .header("Referer", "https://www.google.com")
            .header("User-Agent", agent);
        let page = match app.net.request(&call).await {
            Ok(page) => page,
            Err(reason) => {
                log!("error", CATEGORY, "Error fetching encryptedHostFlags: {reason}");
                return None;
            }
        };
        if page.failed() || page.text().is_empty() {
            let reason = page.error.as_deref().unwrap_or("Unknown error");
            log!("warn", CATEGORY, "Failed to fetch embed page: {} - {reason}", page.status);
            return None;
        }
        let flags =
            regex_captures!(r#""encryptedHostFlags":"([^"]+)""#, page.text()).map(|(_, flags)| flags.to_owned());
        match &flags {
            Some(_) => log!("debug", CATEGORY, "Successfully extracted encryptedHostFlags for {id}"),
            None => log!("debug", CATEGORY, "encryptedHostFlags not found in embed page"),
        }
        flags
    }

    async fn signature_timestamp(&self, app: &App) -> Result<Option<String>, String> {
        match self.cipher.script(app).await? {
            Some(script) => self.cipher.timestamp(app, &script).await.map(Some),
            None => Ok(None),
        }
    }

    async fn player(
        &self,
        app: &App,
        client: &Client,
        viewer: &Viewer,
        id: &str,
        headers: Vec<(String, String)>,
        proxy: Option<&Snapshot>,
    ) -> Loaded2 {
        let mut body = json!({
            "context": client.context(viewer),
            "videoId": id,
            "contentCheckOk": true,
            "attestationRequest": {"omitBotguardData": true},
            "racyCheckOk": true
        });
        if let Some(params) = client.params {
            body["params"] = params.into();
        }
        if client.embedded
            && let Some(flags) = self.host_flags(app, id).await
        {
            body["playbackContext"]["contentPlaybackContext"]["encryptedHostFlags"] = flags.into();
        }
        if client.needs_script {
            match self.signature_timestamp(app).await {
                Ok(Some(timestamp)) => {
                    body["playbackContext"]["contentPlaybackContext"]["signatureTimestamp"] = timestamp.into()
                }
                Ok(None) => {}
                Err(reason) => {
                    log!("warn", &format!("youtube-{}", client.name), "Failed to get signature timestamp: {reason}");
                }
            }
        }
        let mut call = Call::post(format!("{API}/youtubei/v1/player?prettyPrint=false"), body)
            .header("User-Agent", client.agent)
            .plain()
            .via(proxy.map(Snapshot::proxy));
        if let Some(visitor) = client.visitor(viewer) {
            call = call.header("X-Goog-Visitor-Id", visitor);
        }
        if client.embedded {
            call = call.header("Referer", "https://www.youtube.com");
        }
        let unsigned = call.clone();
        let rejected = headers.iter().find_map(|(_, value)| value.strip_prefix("Bearer ")).map(str::to_owned);
        call.headers.extend(headers);
        let mut reply = app.net.request(&call).await?;
        let is_limited =
            filled(js::at(&reply.body, "playabilityStatus.reason")).is_some_and(|why| why.contains(LIMITED));
        if (reply.status == 401 || is_limited)
            && let Some(rejected) = rejected
        {
            if is_limited {
                self.oauth.rest(app, &rejected).await;
            } else {
                self.oauth.reject(app, &rejected).await;
            }
            if let Some(token) = self.oauth.access_token(app).await {
                let call = unsigned.header("Authorization", format!("Bearer {token}"));
                reply = app.net.request(&call).await?;
            }
        }
        if reply.status != 200 {
            log!("error", &format!("youtube-{}", client.name), "Failed to get player data. Status: {}", reply.status);
        }
        Ok(reply)
    }

    async fn read_player(&self, app: &App, client: &Client, response: &Value, id: &str) -> Loaded {
        let category = format!("youtube-{}", client.name);
        if !response.is_object() && !response.is_array() {
            log!("error", &category, "Null or invalid player response for {id}");
            return Ok(empty());
        }
        let error = js::at(response, "error");
        if js::truthy(error) {
            let message = js::to_text(js::at(error, "message"));
            log!("error", &category, "API error for video/short {id}: {message}");
            return Ok(failure(&message, "fault", Some("Upstream")));
        }
        let playability = filled(js::at(response, "playabilityStatus.status"));
        let blocked = playability.is_some_and(|status| status != "OK");
        let microformat = response.get("microformat").filter(|value| !value.is_null());
        if blocked && let Some(microformat) = microformat {
            let missing = match microformat.get("microformatDataRenderer") {
                None => Some("undefined"),
                Some(Value::Null) => Some("null"),
                Some(_) => None,
            };
            if let Some(missing) = missing {
                return Err(format!("Cannot read properties of {missing} (reading 'appName')"));
            }
        }
        let is_music_app = js::at(response, "microformat.microformatDataRenderer.appName") == "YouTube Music";
        if blocked && !is_music_app {
            let message = filled(js::at(response, "playabilityStatus.reason")).unwrap_or("Video not playable.");
            log!("warn", &category, "Video/short {id} not playable: {message}");
            return Ok(failure(message, "common", Some("UpstreamPlayability")));
        }
        let details = js::at(response, "videoDetails");
        if !js::truthy(js::at(details, "videoId")) {
            log!("error", &category, "Missing videoDetails for {id}");
            return Ok(failure("No video details in response.", "fault", Some("NoVideoDetails")));
        }
        let kind = if client.music { "ytmusic" } else { "youtube" };
        match build_track(app, details, kind, None, Some(response)).await? {
            Some(track) => Ok(json!({"loadType": "track", "data": track})),
            None => {
                log!("error", &category, "Failed to build track for {id}");
                Ok(failure("Failed to process video data.", "fault", Some("TrackBuildFailed")))
            }
        }
    }

    fn playlist_limit(app: &App) -> usize {
        app.setting("playback.maxPlaylistLength").as_u64().filter(|limit| *limit > 0).unwrap_or(100) as usize
    }

    async fn read_queue(
        &self,
        app: &App,
        client: &Client,
        viewer: &Viewer,
        list: &str,
        current: Option<&str>,
        response: &Value,
    ) -> Loaded {
        let category = format!("youtube-{}", client.name);
        if !response.is_object() && !response.is_array() {
            return Ok(empty());
        }
        let error = js::at(response, "error");
        if js::truthy(error) {
            let message = filled(js::at(error, "message")).unwrap_or("Failed to fetch playlist.");
            log!("error", &category, "Error loading playlist {list}: {message}");
            return Ok(upstream(message));
        }
        let root = first(
            response,
            &["contents.singleColumnWatchNextResults", "contents.singleColumnMusicWatchNextResultsRenderer"],
        );
        let playlist = js::at(root, "playlist.playlist");
        let queue =
            js::at(root, "tabbedRenderer.watchNextTabbedResultsRenderer.tabs.0.tabRenderer.content.musicQueueRenderer");
        let content = if js::truthy(js::at(playlist, "contents")) {
            js::at(playlist, "contents")
        } else {
            first(queue, &["content.playlistPanelRenderer.contents", "contents"])
        };
        let mut items = content.as_array().cloned().unwrap_or_default();
        if items.is_empty() {
            log!("info", &category, "Playlist {list} is empty or inaccessible.");
            return Ok(empty());
        }
        let limit = Self::playlist_limit(app);
        let playable = |item: &Value| !js::at(item, "playlistPanelVideoRenderer.videoId").is_null();
        if client.music {
            items.retain(playable);
            let path = "content.playlistPanelRenderer.continuations.0.nextContinuationData.continuation";
            let mut next = filled(js::at(queue, path)).map(str::to_owned);
            let mut seen = HashSet::new();
            while let Some(token) = next.take().filter(|token| items.len() < limit && !seen.contains(token)) {
                let body = json!({"context": client.context(viewer), "continuation": token});
                seen.insert(token);
                let call = Call::post(format!("{MUSIC}/youtubei/v1/next"), body)
                    .header("User-Agent", client.agent)
                    .header("X-Goog-Api-Format-Version", "2")
                    .plain();
                let reply = app.net.request(&call).await?;
                if reply.status != 200 || !js::truthy(&reply.body) {
                    break;
                }
                let page = js::at(&reply.body, "continuationContents.playlistPanelContinuation");
                let more: Vec<Value> = js::at(page, "contents")
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|item| playable(item))
                    .cloned()
                    .collect();
                if more.is_empty() {
                    break;
                }
                items.extend(more.into_iter().take(limit - items.len()));
                next = filled(js::at(page, "continuations.0.nextContinuationData.continuation")).map(str::to_owned);
            }
        }
        items.truncate(limit);

        let kind = if client.music { "ytmusic" } else { "youtube" };
        let mut tracks = Vec::with_capacity(items.len());
        let mut selected = 0;
        for (index, item) in items.iter().enumerate() {
            match build_track(app, item, kind, None, None).await {
                Ok(Some(track)) => {
                    if current.is_some_and(|id| js::at(&track, "info.identifier") == id) {
                        selected = index;
                    }
                    tracks.push(track);
                }
                Ok(None) => {}
                Err(reason) => log!("warn", &category, "Failed to build track: {reason}"),
            }
        }
        if tracks.is_empty() {
            log!("info", &category, "No valid tracks parsed from playlist {list}.");
            return Ok(empty());
        }
        let title = Some(js::at(playlist, "title"))
            .filter(|title| js::truthy(title))
            .or_else(|| {
                Some(js::at(queue, "header.musicQueueHeaderRenderer.subtitle.runs.0.text"))
                    .filter(|title| js::truthy(title))
            })
            .cloned()
            .unwrap_or_else(|| "Unknown Playlist".into());
        Ok(json!({
            "loadType": "playlist",
            "data": {"info": {"name": title, "selectedTrack": selected}, "pluginInfo": {}, "tracks": tracks}
        }))
    }

    async fn read_browse(&self, app: &App, client: &Client, viewer: &Viewer, list: &str, response: &Value) -> Loaded {
        let category = format!("youtube-{}", client.name);
        if !response.is_object() && !response.is_array() {
            return Ok(empty());
        }
        let error = js::at(response, "error");
        if js::truthy(error) {
            let message = filled(js::at(error, "message")).unwrap_or("Failed to browse playlist.");
            log!("error", &category, "Error browsing playlist {list}: {message}");
            return Ok(upstream(message));
        }
        let section = js::at(
            response,
            "contents.singleColumnBrowseResultsRenderer.tabs.0.tabRenderer.content.sectionListRenderer.contents.0",
        );
        let shelf = first(section, &["musicPlaylistShelfRenderer", "playlistVideoListRenderer"]);
        let mut items = js::at(shelf, "contents").as_array().cloned().unwrap_or_default();
        if items.is_empty() {
            log!("info", &category, "Browse playlist {list} is empty or inaccessible.");
            return Ok(empty());
        }
        let limit = Self::playlist_limit(app);
        items.retain(|item| js::at(item, "messageRenderer").is_null());
        let mut next = filled(js::at(shelf, "continuations.0.nextContinuationData.continuation")).map(str::to_owned);
        let mut seen = HashSet::new();
        while let Some(token) = next.take().filter(|token| items.len() < limit && !seen.contains(token)) {
            let body = json!({"context": client.context(viewer), "continuation": token});
            seen.insert(token);
            let call = Call::post(format!("{API}/youtubei/v1/browse"), body)
                .header("User-Agent", client.agent)
                .header("X-YouTube-Client-Name", "3")
                .header("X-YouTube-Client-Version", client.version)
                .plain();
            let reply = app.net.request(&call).await?;
            if reply.status != 200 || !js::truthy(&reply.body) {
                break;
            }
            let page = js::at(&reply.body, "continuationContents.playlistVideoListContinuation");
            let more = js::at(page, "contents").as_array().cloned().unwrap_or_default();
            if more.is_empty() {
                break;
            }
            items.extend(more.into_iter().take(limit - items.len()));
            next = filled(js::at(page, "continuations.0.nextContinuationData.continuation")).map(str::to_owned);
        }
        items.truncate(limit);

        let mut tracks = Vec::with_capacity(items.len());
        for item in &items {
            match build_track(app, item, "youtube", Some("youtube"), Some(response)).await {
                Ok(Some(track)) => tracks.push(track),
                Ok(None) => {}
                Err(reason) => log!("warn", &category, "Failed to build track: {reason}"),
            }
        }
        if tracks.is_empty() {
            log!("info", &category, "No valid tracks parsed from browse playlist {list}.");
            return Ok(empty());
        }
        let titles = [
            "header.pageHeaderRenderer.pageTitle",
            "header.musicDetailHeaderRenderer.title.runs.0.text",
            "header.musicEditablePlaylistDetailHeaderRenderer.header.musicDetailHeaderRenderer.title.runs.0.text",
        ];
        let title =
            titles.iter().map(|path| js::at(response, path)).find(|title| title.is_string() && js::truthy(title));
        let title = title.cloned().unwrap_or_else(|| "Unknown Playlist".into());
        Ok(json!({
            "loadType": "playlist",
            "data": {"info": {"name": title, "selectedTrack": 0}, "pluginInfo": {}, "tracks": tracks}
        }))
    }

    async fn resolve_video(&self, app: &App, client: &Client, viewer: &Viewer, url: &str) -> Loaded {
        let Some(id) = video_id(url) else {
            log!("error", client.label, "Could not parse video ID from URL: {url}");
            return Ok(failure("Invalid video URL.", "common", Some("Input")));
        };
        let headers = self.sign_in_headers(app, client).await;
        let reply = self.player(app, client, viewer, id, headers, None).await?;
        if reply.status != 200 {
            let message = format!("Failed to load video/short player data. Status: {}", reply.status);
            log!("error", client.log, "{message}");
            return Ok(upstream(&message));
        }
        self.read_player(app, client, &reply.body, id).await
    }

    async fn resolve_playlist(&self, app: &App, client: &Client, viewer: &Viewer, url: &str) -> Loaded {
        let Some(list) = list_parameter(url) else {
            if client.music {
                return Ok(empty());
            }
            log!("error", client.label, "Could not parse playlist ID from URL: {url}");
            return Ok(failure("Invalid playlist URL.", "common", Some("Input")));
        };
        if client.music {
            let body = json!({
                "context": client.context(viewer),
                "playlistId": list,
                "enablePersistentPlaylistPanel": true,
                "isAudioOnly": true
            });
            let call = Call::post(format!("{MUSIC}/youtubei/v1/next"), body)
                .header("User-Agent", client.agent)
                .header("X-Goog-Api-Format-Version", "2")
                .plain();
            let reply = app.net.request(&call).await?;
            if reply.status != 200 || !js::truthy(&reply.body) {
                return Ok(empty());
            }
            return self.read_queue(app, client, viewer, list, None, &reply.body).await;
        }

        let current = video_parameter(url);
        let radio = list.starts_with("RD");
        let is_android = client.key == "Android";
        let mut body = if is_android && !radio {
            json!({"context": client.context(viewer), "browseId": format!("VL{list}")})
        } else {
            json!({"context": client.context(viewer), "playlistId": list, "contentCheckOk": true, "racyCheckOk": true})
        };
        if radio && let Some(id) = current {
            body["videoId"] = id.into();
        }
        let endpoint = if is_android && !radio { "browse" } else { "next" };
        let mut call =
            Call::post(format!("{API}/youtubei/v1/{endpoint}"), body).header("User-Agent", client.agent).plain();
        if is_android {
            log!("debug", client.label, "User-Agent for playlist request: {}", client.agent);
            if let Some(visitor) = client.visitor(viewer) {
                call = call.header("X-Goog-Visitor-Id", visitor);
            }
            call = call.header("X-YouTube-Client-Name", "3").header("X-YouTube-Client-Version", client.version);
        }
        let reply = app.net.request(&call).await?;
        let told =
            Some(js::at(&reply.body, "error")).filter(|error| client.reports_playlist_error && js::truthy(error));
        if reply.status != 200 || told.is_some() {
            let message = told
                .and_then(|error| filled(js::at(error, "message")))
                .map_or_else(|| format!("Failed to fetch playlist. Status: {}", reply.status), str::to_owned);
            log!("error", client.log, "Error loading playlist {list}: {message}");
            return Ok(upstream(&message));
        }
        if endpoint == "browse" {
            self.read_browse(app, client, viewer, list, &reply.body).await
        } else {
            self.read_queue(app, client, viewer, list, current, &reply.body).await
        }
    }

    async fn resolve_with(&self, app: &App, client: &Client, url: &str) -> Loaded {
        let viewer = self.viewer(app, false);
        match url_kind(url, client.music) {
            UrlKind::Video | UrlKind::Shorts => self.resolve_video(app, client, &viewer, url).await,
            UrlKind::Playlist => self.resolve_playlist(app, client, &viewer, url).await,
            UrlKind::Unknown => Ok(empty()),
        }
    }

    async fn search_with(
        &self,
        app: &App,
        client: &Client,
        query: &str,
        kind: &str,
        proxy: Option<&Snapshot>,
    ) -> Loaded {
        let viewer = self.viewer(app, false);
        let (url, params) = match client.search {
            Search::Nothing => return Ok(json!({"loadType": "search", "data": []})),
            Search::Unsupported => return Ok(empty()),
            Search::Sections => {
                let params = match kind {
                    "playlist" | "album" => "oAIBEgIQAw%3D%3D",
                    "artist" | "channel" => "oAIBEgIQAg%3D%3D",
                    _ => "oAIBEgIQAQ%3D%3D",
                };
                (format!("{API}/youtubei/v1/search"), params)
            }
            Search::LastSection { host, params } => (format!("{host}/youtubei/v1/search"), params),
            Search::Music { url, params } => {
                let index = match kind {
                    "playlist" => 1,
                    "album" => 2,
                    "artist" => 3,
                    _ => 0,
                };
                (url.to_owned(), params[index])
            }
        };
        let source = if client.music { "ytmusic" } else { "youtube" };
        let body = json!({"context": client.context(&viewer), "query": query, "params": params});
        let mut call = Call::post(url, body)
            .header("User-Agent", client.agent)
            .header("X-Goog-Api-Format-Version", "2")
            .plain()
            .via(proxy.map(Snapshot::proxy));
        if client.key == "Android" {
            if let Some(visitor) = client.visitor(&viewer) {
                call = call.header("X-Goog-Visitor-Id", visitor);
            }
            call = call.header("X-YouTube-Client-Name", "3").header("X-YouTube-Client-Version", client.version);
        }
        let catches = matches!(client.key, "Android" | "VisionOs" | "AndroidVR");
        let started = std::time::Instant::now();
        let reply = app.net.request(&call).await;
        if let Some(proxy) = proxy {
            let (ok, status) = reply.as_ref().map_or((false, 500), |reply| (!reply.failed(), reply.status));
            self.proxies.report(&proxy.url, ok, status, started.elapsed());
        }
        let result = match reply {
            Ok(reply) => self.read_search(app, client, source, query, reply).await,
            Err(reason) => Err(reason),
        };
        result.or_else(|reason| {
            if !catches {
                return Err(reason);
            }
            log!("error", client.label, "Exception during search for '{query}': {reason}");
            Ok(failure(&reason, "fault", Some("Exception")))
        })
    }

    async fn read_search(&self, app: &App, client: &Client, source: &str, query: &str, reply: Reply) -> Loaded {
        if reply.failed() {
            let message = reply
                .error
                .unwrap_or_else(|| format!("Failed to load results from {source}. Status: {}", reply.status));
            log!("error", client.label, "{message}");
            return Ok(upstream(&message));
        }
        let result = reply.body;
        if !js::truthy(&result) {
            log!("debug", client.label, "Empty search result for '{query}'.");
            return Ok(empty());
        }
        let error = js::at(&result, "error");
        if js::truthy(error) {
            let message = js::to_text(js::at(error, "message"));
            log!("error", client.label, "Error from {source} search API: {message}");
            return Ok(failure(&message, "fault", Some("Upstream")));
        }
        let limit = app.setting("search.maxResults").as_u64().filter(|limit| *limit > 0).unwrap_or(10) as usize;
        let items: Vec<&Value> = match client.search {
            Search::Music { .. } => music_shelf(&result),
            Search::Sections => section_items(&result),
            _ => {
                let sections = js::at(&result, "contents.sectionListRenderer.contents").as_array();
                let last = sections.and_then(|sections| sections.last());
                let videos = last.map(|section| js::at(section, "itemSectionRenderer.contents"));
                videos.and_then(Value::as_array).into_iter().flatten().collect()
            }
        };
        if items.is_empty() {
            log!("debug", client.label, "No matches found on {source} for: {query}");
            return Ok(empty());
        }
        let has = |item: &Value, keys: &[&str]| keys.iter().any(|key| js::truthy(js::at(item, key)));
        let total = items.len();
        let wanted: Vec<&Value> = match client.search {
            Search::Music { .. } => items
                .into_iter()
                .filter(|item| {
                    has(item, &["musicResponsiveListItemRenderer", "musicTwoColumnItemRenderer"])
                        || (client.key == "WebRemix" && has(item, &["videoId"]))
                })
                .collect(),
            Search::Sections => items.into_iter().filter(|item| is_result(item)).take(limit).collect(),
            _ if total > limit => items
                .into_iter()
                .filter(|item| has(item, &["videoRenderer", "compactVideoRenderer"]))
                .take(limit)
                .collect(),
            _ => items,
        };
        let mut tracks = Vec::with_capacity(wanted.len());
        for item in wanted {
            let track = if client.music {
                build_track(app, item, "ytmusic", Some("ytmusic"), Some(&result)).await?
            } else {
                build_track(app, item, "youtube", None, None).await?
            };
            tracks.extend(track);
        }
        if tracks.is_empty() && !client.music {
            log!("debug", client.label, "No processable tracks found on {source} for: {query}");
            return Ok(empty());
        }
        Ok(json!({"loadType": "search", "data": tracks}))
    }

    async fn search_by(&self, app: &App, query: &str, term: &str, kind: &str) -> Value {
        let clients = if term == "ytmsearch" {
            vec![String::from("WebRemix"), String::from("Music")]
        } else {
            names(js::at(&self.config, "clients.search"))
        };
        let mut errors = Vec::new();
        for name in clients {
            let Some(client) = find(&name) else { continue };
            log!("debug", "YouTube", "Attempting {kind} search with client: {name}");
            let proxy = if name == "Android" { self.proxies.pick() } else { None };
            let message = match self.search_with(app, client, query, kind, proxy.as_ref()).await {
                Ok(result) if has_type(&result, &["search"]) => {
                    log!("debug", "YouTube", "Search successful with client: {name}");
                    return result;
                }
                Ok(result) => {
                    log!("debug", "YouTube", "Client {name} returned empty or failed search.");
                    filled(js::at(&result, "data.message")).unwrap_or("Client returned empty or failed.").to_owned()
                }
                Err(reason) => {
                    log!("warn", "YouTube", "Client {name} threw an exception during search: {reason}");
                    reason
                }
            };
            errors.push(json!({"client": name, "message": message}));
        }
        let message = "No search results found from any configured client.";
        log!("error", "YouTube", "{message}");
        all_failed(message, "All clients failed.", &errors)
    }

    async fn recommendations(&self, app: &App, query: &str) -> Value {
        let id = if regex_is_match!("^[a-zA-Z0-9_-]{11}$", query) {
            query.to_owned()
        } else {
            let result = self.search_by(app, query, "ytmsearch", "track").await;
            match found_tracks(&result).first().and_then(|track| js::at(track, "info.identifier").as_str()) {
                Some(id) => id.to_owned(),
                None => return empty(),
            }
        };
        let mut mix = None;
        for (key, url, label) in [("WebRemix", MUSIC, "Music"), ("TV", "https://www.youtube.com", "TV")] {
            let Some(client) = find(key) else { continue };
            log!("debug", "YouTube", "Attempting recommendations with {key} client");
            match self.resolve_with(app, client, &format!("{url}/playlist?list=RD{id}")).await {
                Ok(result) if has_type(&result, &["playlist"]) => {
                    mix = Some(result);
                    break;
                }
                Ok(_) => {}
                Err(reason) => log!("debug", "YouTube", "{label} client failed for recommendations: {reason}"),
            }
        }
        let tracks: Vec<Value> = mix
            .as_ref()
            .and_then(|mix| js::at(mix, "data.tracks").as_array())
            .into_iter()
            .flatten()
            .filter(|track| js::at(track, "info.identifier") != id.as_str())
            .cloned()
            .collect();
        if mix.is_none_or(|mix| js::at(&mix, "data.tracks").as_array().is_none_or(Vec::is_empty)) {
            return empty();
        }
        json!({
            "loadType": "playlist",
            "data": {
                "info": {"name": "YouTube Recommendations", "selectedTrack": 0},
                "pluginInfo": {"type": "recommendations"},
                "tracks": tracks
            }
        })
    }

    async fn resolve_music(&self, app: &App, url: &str) -> Loaded {
        let mut errors = Vec::new();
        for name in ["WebRemix", "Music"] {
            let Some(client) = find(name) else { continue };
            log!("debug", "YouTube", "Attempting to resolve YouTube Music URL with {name} client.");
            let result = match self.resolve_with(app, client, url).await {
                Ok(result) => result,
                Err(reason) => {
                    log!("warn", "YouTube", "{name} client threw an exception during Music URL resolve: {reason}");
                    errors.push(json!({"client": name, "message": reason}));
                    continue;
                }
            };
            if has_type(&result, &["track", "playlist"]) {
                log!("debug", "YouTube", "Successfully resolved YouTube Music URL with {name} client.");
                return Ok(result);
            }
            if js::at(&result, "exception.cause") == "UpstreamPlayability"
                && let Some(result) = self.resolve_music_elsewhere(app, name, url).await?
            {
                return Ok(result);
            }
            let message = filled(js::at(&result, "exception.message"))
                .map_or_else(|| format!("{name} client returned empty or failed."), str::to_owned);
            errors.push(json!({"client": name, "message": message}));
            log!("debug", "YouTube", "{name} client returned empty or failed for Music URL.");
        }
        let message = "All music clients failed for direct Music URL.";
        log!("error", "YouTube", "{message}");
        Ok(all_failed(message, "MusicClientsFailure", &errors))
    }

    async fn resolve_music_elsewhere(&self, app: &App, name: &str, url: &str) -> Result<Option<Value>, String> {
        let list = list_parameter(url);
        let video = video_parameter(url);
        let Some(id) = list.or(video) else { return Ok(None) };
        log!(
            "warn",
            "YouTube",
            "{name} client returned Playability Error for {id}. Attempting fallback to standard YouTube client."
        );
        let plain = match (list, video) {
            (Some(list), Some(video)) => format!("https://www.youtube.com/playlist?list={list}&v={video}"),
            (Some(list), None) => format!("https://www.youtube.com/playlist?list={list}"),
            _ => format!("https://www.youtube.com/watch?v={id}"),
        };
        let mut result = self.resolve_url(app, &plain).await?;
        if !has_type(&result, &["track", "playlist", "empty"]) {
            return Ok(None);
        }
        if has_type(&result, &["track"]) {
            if let Some(info) = result["data"].get_mut("info") {
                info["sourceName"] = "ytmusic".into();
                info["uri"] = url.into();
            }
        } else if has_type(&result, &["playlist"]) {
            for track in result["data"]["tracks"].as_array_mut().into_iter().flatten() {
                if let Some(info) = track.get_mut("info") {
                    let uri = format!("{MUSIC}/watch?v={}", js::to_text(js::at(info, "identifier")));
                    info["sourceName"] = "ytmusic".into();
                    info["uri"] = uri.into();
                }
            }
        }
        Ok(Some(result))
    }

    fn resolve_url<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            let mut result = self.resolve_plain(app, url).await?;
            if js::truthy(js::at(&self.config, "mirrorOfficialAlbums"))
                && url.contains("list=OLAK")
                && has_type(&result, &["playlist"])
            {
                for track in result["data"]["tracks"].as_array_mut().into_iter().flatten() {
                    let uri = js::to_text(js::at(track, "info.uri"));
                    if !uri.contains("olak=true") {
                        let separator = if uri.contains('?') { '&' } else { '?' };
                        track["info"]["uri"] = format!("{uri}{separator}olak=true").into();
                        track["encoded"] = crate::track::encode(&info_of(&track["info"]), &[])?.into();
                    }
                }
            }
            Ok(result)
        }
        .boxed()
    }

    async fn resolve_plain(&self, app: &App, url: &str) -> Loaded {
        let live = regex_captures!(r"^https?://(?:www\.)?youtube\.com/live/([A-Za-z0-9_-]+)", url);
        let normalized = live.map(|(_, id)| format!("https://www.youtube.com/watch?v={id}"));
        let url = normalized.as_deref().unwrap_or(url);
        if live.is_some() {
            log!("debug", "YouTube", "Normalized live URL to: {url}");
        }
        if url.contains("music.youtube.com") {
            return self.resolve_music(app, url).await;
        }
        let configured = names(first(&self.config, &["clients.resolve", "clients.playback"]));
        log!("debug", "YouTube", "Using resolve clients: {}", configured.join(", "));
        let mut errors = Vec::new();
        if url_kind(url, false) == UrlKind::Playlist
            && let Some(android) = find("Android")
        {
            log!("debug", "YouTube", "Attempting to resolve playlist with Android client.");
            let message = match self.resolve_with(app, android, url).await {
                Ok(result) if has_type(&result, &["track", "playlist", "empty"]) => {
                    log!("debug", "YouTube", "Successfully resolved playlist with Android client.");
                    return Ok(result);
                }
                Ok(_) => {
                    log!("debug", "YouTube", "Android client returned empty or failed to resolve playlist.");
                    String::from("Android client failed for playlist.")
                }
                Err(reason) => {
                    log!("warn", "YouTube", "Android client threw an exception during playlist resolve: {reason}");
                    reason
                }
            };
            errors.push(json!({"client": "Android", "message": message}));
        }
        for name in configured {
            let Some(client) = find(&name).filter(|client| client.key != "Music") else { continue };
            log!("debug", "YouTube", "Attempting to resolve URL with client: {name}");
            let message = match self.resolve_with(app, client, url).await {
                Ok(result) if has_type(&result, &["track", "playlist", "empty"]) => {
                    log!("debug", "YouTube", "Successfully resolved URL with client: {name}");
                    return Ok(result);
                }
                Ok(_) => {
                    log!("debug", "YouTube", "Client {name} returned empty or failed to resolve URL.");
                    String::from("Client returned empty or failed.")
                }
                Err(reason) => {
                    log!("warn", "YouTube", "Client {name} threw an exception during resolve: {reason}");
                    reason
                }
            };
            errors.push(json!({"client": name, "message": message}));
        }
        let message = "All clients failed to resolve the URL.";
        log!("error", "YouTube", "{message}");
        Ok(all_failed(message, "All clients failed.", &errors))
    }
}

type Loaded2 = Result<Reply, String>;

fn section_items(result: &Value) -> Vec<&Value> {
    let sections = js::at(result, "contents.sectionListRenderer.contents").as_array().into_iter().flatten();
    sections
        .filter_map(|section| {
            let contents = js::at(section, "itemSectionRenderer.contents");
            let contents = if js::truthy(contents) {
                contents
            } else {
                let shelf = first(section, &["shelfRenderer", "richShelfRenderer"]);
                first(shelf, &["content.verticalListRenderer.items", "content.richGridRenderer.contents"])
            };
            contents.as_array()
        })
        .flatten()
        .map(|item| {
            Some(js::at(item, "richItemRenderer.content")).filter(|content| js::truthy(content)).unwrap_or(item)
        })
        .collect()
}

fn is_result(item: &Value) -> bool {
    const KINDS: &[&str] =
        &["videoRenderer", "compactVideoRenderer", "playlistRenderer", "compactPlaylistRenderer", "channelRenderer"];
    let model = js::at(item, "elementRenderer.newElement.type.componentType.model");
    KINDS.iter().any(|kind| js::truthy(js::at(item, kind)))
        || js::truthy(js::at(model, "compactChannelModel"))
        || js::truthy(js::at(model, "compactPlaylistModel"))
}

fn music_shelf(result: &Value) -> Vec<&Value> {
    let tab = js::at(result, "contents.tabbedSearchResultsRenderer.tabs.0.tabRenderer.content");
    ["sectionListRenderer.contents", "musicSplitViewRenderer.mainContent.sectionListRenderer.contents"]
        .iter()
        .filter_map(|path| js::at(tab, path).as_array())
        .find_map(|sections| {
            sections.iter().map(|section| js::at(section, "musicShelfRenderer")).find(|shelf| js::truthy(shelf))
        })
        .and_then(|shelf| js::at(shelf, "contents").as_array())
        .into_iter()
        .flatten()
        .collect()
}

impl Source for YouTube {
    fn traits(&self) -> Traits {
        Traits {
            other_names: &["ytmusic"],
            search_terms: &["ytsearch", "ytmsearch", "ytrec"],
            patterns: vec![
                Regex::clone(regex!(
                    r"^https?://(?:www\.)?(?:youtube\.com/(?:watch\?v=[A-Za-z0-9_-]+(?:&list=[A-Za-z0-9_-]+)?|playlist\?list=[A-Za-z0-9_-]+|live/[A-Za-z0-9_-]+)|youtu\.be/[A-Za-z0-9_-]+)"
                )),
                Regex::clone(regex!(r"^https?://(?:www\.)?youtube\.com/shorts/[A-Za-z0-9_-]+")),
                Regex::clone(regex!(
                    r"^https?://music\.youtube\.com/(?:watch\?v=[A-Za-z0-9_-]+(?:&list=[A-Za-z0-9_-]+)?|playlist\?list=[A-Za-z0-9_-]+)"
                )),
            ],
            priority: 100,
        }
    }

    fn setup<'a>(&'a self, app: &'a App) -> Task<'a, bool> {
        async move {
            log!("info", "YouTube", "Setting up YouTube source...");
            let ready: Vec<&str> = CLIENTS.iter().map(|client| client.key).collect();
            log!("debug", "YouTube", "Initialized clients: {}", ready.join(", "));
            self.oauth.restore(app).await;
            tokio::join!(self.refresh_visitor(app), self.load_player_script(app));
            log!("info", "YouTube", "YouTube source setup complete.");
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, term: &'a str, kind: &'a str) -> Task<'a, Loaded> {
        async move {
            Ok(if term == "ytrec" {
                self.recommendations(app, query).await
            } else {
                self.search_by(app, query, term, kind).await
            })
        }
        .boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        self.resolve_url(app, url)
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        self.open(app, request).boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, want: Want) -> Task<'a, Loaded> {
        self.stream_url(app, track, want)
    }

    fn chapters<'a>(&'a self, app: &'a App, track: &'a TrackInfo) -> Task<'a, Vec<Value>> {
        async move {
            self.find_chapters(app, track).await.unwrap_or_else(|reason| {
                log!("error", "YouTube", "Failed to fetch chapters: {reason}");
                Vec::new()
            })
        }
        .boxed()
    }

    fn as_youtube(&self) -> Option<&YouTube> {
        Some(self)
    }

    fn upkeep<'a>(&'a self, app: &'a App) -> Task<'a, ()> {
        async move {
            let mut visitors = tokio::time::interval(HOUR);
            let mut failing = tokio::time::interval(FAILING_RESET);
            let mut timestamps = tokio::time::interval(TIMESTAMP_RESET);
            visitors.tick().await;
            failing.tick().await;
            timestamps.tick().await;
            loop {
                tokio::select! {
                    _ = visitors.tick() => self.refresh_visitor(app).await,
                    _ = timestamps.tick() => self.cipher.forget_timestamps(),
                    _ = failing.tick() => {
                        if let Ok(mut failing) = self.failing.lock() {
                            failing.clear();
                        }
                    }
                }
            }
        }
        .boxed()
    }
}
