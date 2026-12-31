use std::sync::RwLock;

use futures_util::FutureExt;
use futures_util::future::{join_all, select_ok};
use lazy_regex::{Regex, regex, regex_captures, regex_is_match};
use serde_json::{Value, json};
use url::Url;
use url::form_urlencoded::Serializer;

use super::{Audio, Loaded, Source, Task, Traits, Want, empty, failure, track_of};
use crate::app::App;
use crate::hls::{self, Hls};
use crate::js;
use crate::log;
use crate::net::Call;
use crate::streams::{self, AudioStream, StreamRequest};
use crate::track::TrackInfo;

const API: &str = "https://api-v2.soundcloud.com";
const CLIENT_KEY: &str = "soundcloud_client_id";
const WEEK_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const URL_LIFETIME_MS: i64 = 15 * 60 * 1000;
const BATCH: usize = 50;

pub struct SoundCloud {
    client_id: RwLock<Option<String>>,
}

fn client_id_in(text: &str) -> Option<&str> {
    let found = regex_captures!(r#"(?:[?&/]?(?:client_id)[\s:=&]*"?|"data":\{"id":")([A-Za-z0-9]{32})"?"#, text);
    found.map(|(_, id)| id)
}

fn problem(message: &str) -> Value {
    failure(message, "fault", Some("Unknown"))
}

fn refusal(message: &str) -> Value {
    json!({"exception": {"message": message, "severity": "fault", "cause": "Unknown"}})
}

fn log_error(what: &str, reason: &str) {
    log!("error", "Sources", "{what}: {reason}");
}

fn query(pairs: &[(&str, &str)]) -> String {
    Serializer::new(String::new()).extend_pairs(pairs).finish()
}

fn kind_named(name: &str) -> Option<&'static str> {
    Some(match name {
        "track" | "tracks" | "sounds" | "sound" => "tracks",
        "playlist" | "playlists" | "set" | "sets" => "playlists",
        "album" | "albums" => "albums",
        "artist" | "artists" | "user" | "users" | "people" => "users",
        "all" | "everything" => "all",
        _ => return None,
    })
}

fn or_null(value: &Value, fallback: Value) -> Value {
    if value.is_null() { fallback } else { value.clone() }
}

fn info(
    title: Value,
    author: Value,
    length: Value,
    item: &Value,
    seekable: bool,
    artwork: &Value,
    isrc: Value,
) -> Value {
    let id = js::at(item, "id");
    json!({
        "title": title,
        "author": author,
        "length": length,
        "identifier": if id.is_null() { String::new() } else { js::to_text(id) },
        "isSeekable": seekable,
        "isStream": false,
        "uri": or_null(js::at(item, "permalink_url"), "".into()),
        "artworkUrl": artwork,
        "isrc": isrc,
        "sourceName": "soundcloud",
        "position": 0
    })
}

fn track(item: &Value) -> Loaded {
    let info = info(
        or_null(js::at(item, "title"), "Unknown".into()),
        or_null(js::at(item, "user.username"), "Unknown".into()),
        or_null(js::at(item, "duration"), 0.into()),
        item,
        true,
        js::at(item, "artwork_url"),
        js::at(item, "publisher_metadata.isrc").clone(),
    );
    track_of(info, json!({}))
}

fn user(item: &Value) -> Loaded {
    let title = or_null(js::at(item, "username"), "Unknown".into());
    let info = info(title, "SoundCloud".into(), 0.into(), item, false, js::at(item, "avatar_url"), Value::Null);
    let plugin = json!({
        "type": "user",
        "followers": or_null(js::at(item, "followers_count"), 0.into()),
        "trackCount": or_null(js::at(item, "track_count"), 0.into())
    });
    track_of(info, plugin)
}

fn collection(item: &Value, kind: &str) -> Loaded {
    let title = or_null(js::at(item, "title"), "Unknown".into());
    let author = or_null(js::at(item, "user.username"), "Unknown".into());
    let info = info(title, author, 0.into(), item, true, js::at(item, "artwork_url"), Value::Null);
    track_of(info, json!({"type": kind, "trackCount": or_null(js::at(item, "track_count"), 0.into())}))
}

fn results(items: &[Value], kind: &str, limit: usize) -> Result<Vec<Value>, String> {
    let of_kind = |item: &Value, name: &str| js::at(item, "kind") == name;
    let build = |item: &Value| -> Option<Loaded> {
        match kind {
            "users" => (of_kind(item, "user") || item.get("username").is_some()).then(|| user(item)),
            "albums" => (of_kind(item, "playlist") || item.get("title").is_some()).then(|| collection(item, "album")),
            "playlists" => {
                (of_kind(item, "playlist") || item.get("title").is_some()).then(|| collection(item, "playlist"))
            }
            "all" if of_kind(item, "track") => Some(track(item)),
            "all" if of_kind(item, "user") => Some(user(item)),
            "all" if of_kind(item, "playlist") => {
                let album = js::truthy(js::at(item, "is_album"));
                Some(collection(item, if album { "album" } else { "playlist" }))
            }
            "all" => None,
            _ => of_kind(item, "track").then(|| track(item)),
        }
    };
    items.iter().filter_map(build).take(limit).collect()
}

fn parse_search(raw: &str, given: &str) -> (&'static str, String) {
    let raw = js::trim(raw);
    let text = regex_captures!("^scsearch:?(.*)$"is, raw).map_or(raw, |(_, rest)| rest);
    if let Some(at) = text.find(':').filter(|at| (1..=12).contains(at))
        && let Some(kind) = kind_named(&text[..at].to_lowercase())
    {
        return (kind, js::trim(&text[at + 1..]).to_owned());
    }
    let given = js::trim(given).to_lowercase();
    let given = given.strip_prefix("scsearch:").unwrap_or(if given == "scsearch" { "tracks" } else { &given });
    (kind_named(given).unwrap_or("tracks"), text.to_owned())
}

impl SoundCloud {
    pub fn new(config: &Value) -> Self {
        let id = js::at(config, "clientId").as_str().filter(|id| !id.is_empty()).map(str::to_owned);
        Self { client_id: RwLock::new(id) }
    }

    fn id(&self) -> String {
        self.client_id.read().ok().and_then(|id| id.clone()).unwrap_or_default()
    }

    fn keep(&self, id: &str) {
        if let Ok(mut current) = self.client_id.write() {
            *current = Some(id.to_owned());
        }
    }

    async fn find_client_id(&self, app: &App) -> bool {
        let page = match app.net.request(&Call::get("https://soundcloud.com")).await {
            Ok(page) if page.error.is_none() => page,
            Ok(page) => {
                log_error("Failed to load SoundCloud main page", &page.error.unwrap_or_default());
                return false;
            }
            Err(reason) => {
                log_error("Setup failed", &reason);
                return false;
            }
        };
        let mut id = client_id_in(page.text()).map(str::to_owned);
        if let Some(id) = &id {
            log!("debug", "Sources", "SoundCloud client_id ({id}) Found from main page");
        } else if page.body.is_string() {
            let assets = regex!(r"https://a-v2\.sndcdn\.com/assets/[a-zA-Z0-9-]+\.js");
            let lookups: Vec<_> = assets
                .find_iter(page.text())
                .map(|asset| {
                    let call = Call::get(asset.as_str()).http1();
                    async move {
                        let asset = app.net.request(&call).await?;
                        client_id_in(asset.text())
                            .map(str::to_owned)
                            .ok_or_else(|| String::from("No client_id found in asset"))
                    }
                    .boxed()
                })
                .collect();
            if lookups.is_empty() {
                log!("warn", "Sources", "SoundCloud asset URL not found");
                return false;
            }
            match select_ok(lookups).await {
                Ok((found, _)) => id = Some(found),
                Err(_) => {
                    log!("warn", "Sources", "client_id not found in any assets");
                    return false;
                }
            }
        }
        if let Some(id) = id {
            self.keep(&id);
            app.credentials.set(CLIENT_KEY, id.clone().into(), WEEK_MS);
            log!("info", "Sources", "Loaded SoundCloud (clientId: {id})");
        }
        true
    }

    async fn search_kind(&self, app: &App, raw: &str, given: &str) -> Loaded {
        let (kind, text) = parse_search(raw, given);
        if text.is_empty() {
            return Ok(problem("Invalid query"));
        }
        let endpoint = match kind {
            "all" => String::from("/search"),
            kind => format!("/search/{kind}"),
        };
        let limit = app.setting("search.maxResults").as_u64().unwrap_or(50);
        let shown = limit.to_string();
        let id = self.id();
        let mut pairs = vec![
            ("q", text.as_str()),
            ("client_id", id.as_str()),
            ("limit", shown.as_str()),
            ("offset", "0"),
            ("linked_partitioning", "1"),
        ];
        if kind == "all" {
            pairs.push(("facet", "model"));
        }
        let attempt = async {
            let reply = app.net.request(&Call::get(format!("{API}{endpoint}?{}", query(&pairs))).http1()).await?;
            if reply.status != 200 {
                return Ok(problem(&format!("Status: {}", reply.status)));
            }
            let items = js::at(&reply.body, "collection").as_array().map(Vec::as_slice).unwrap_or_default();
            if !js::truthy(js::at(&reply.body, "total_results")) && items.is_empty() {
                log!("debug", "Sources", "No SoundCloud results for '{text}' (type: {kind})");
                return Ok(empty());
            }
            let data = results(items, kind, limit as usize)?;
            log!("debug", "Sources", "Found {} SoundCloud results for '{text}' (type: {kind})", data.len());
            Ok(json!({"loadType": "search", "data": data}))
        };
        attempt.await.or_else(|reason: String| {
            log_error("Search failed", &reason);
            Ok(problem(&reason))
        })
    }

    async fn expand(&self, app: &App, short: &str) -> Result<Option<String>, String> {
        let reply = app.net.request(&Call::new(http::Method::HEAD, short).http1()).await?;
        let expanded = Some(reply.final_url).filter(|url| url != short);
        Ok(expanded.map(|url| url.split('?').next().unwrap_or_default().to_owned()).filter(|url| !url.is_empty()))
    }

    async fn resolve_api(&self, app: &App, url: &str) -> Loaded {
        let id = self.id();
        let call = Call::get(format!("{API}/resolve?{}", query(&[("url", url), ("client_id", &id)]))).http1();
        let reply = app.net.request(&call).await?;
        match reply.status {
            404 => return Ok(empty()),
            200 => {}
            status => return Ok(problem(&format!("Status: {status}"))),
        }
        match js::at(&reply.body, "kind").as_str().filter(|kind| !kind.is_empty()) {
            None => Ok(problem("Invalid response")),
            Some("track") => Ok(json!({"loadType": "track", "data": track(&reply.body)?})),
            Some("playlist") => self.playlist(app, &reply.body).await,
            Some(_) => Ok(empty()),
        }
    }

    async fn playlist(&self, app: &App, body: &Value) -> Loaded {
        let listed = js::at(body, "tracks").as_array().map(Vec::as_slice).unwrap_or_default();
        let is_complete = |item: &&Value| item.get("title").is_some() && item.get("user").is_some();
        let mut complete: Vec<Value> = listed.iter().filter(is_complete).cloned().collect();
        let limit = app.setting("playback.maxPlaylistLength").as_u64().unwrap_or(100) as usize;
        let ids: Vec<String> = listed
            .iter()
            .filter(|item| !is_complete(item))
            .map(|item| js::at(item, "id"))
            .filter(|id| id.is_number())
            .map(js::to_text)
            .take(limit.saturating_sub(complete.len()))
            .collect();
        let client = self.id();
        let batches = ids.chunks(BATCH).map(|chunk| {
            let call =
                Call::get(format!("{API}/tracks?{}", query(&[("ids", &chunk.join(",")), ("client_id", &client)])))
                    .http1();
            async move {
                match app.net.request(&call).await {
                    Ok(reply) => reply.body.as_array().cloned().unwrap_or_default(),
                    Err(reason) => {
                        log_error("Batch fetch failed", &reason);
                        Vec::new()
                    }
                }
            }
        });
        complete.extend(join_all(batches).await.into_iter().flatten());
        complete.truncate(limit);
        let tracks: Vec<Value> =
            complete.iter().filter(|item| js::truthy(js::at(item, "title"))).map(track).collect::<Result<_, _>>()?;
        let title = js::at(body, "title");
        let name = if js::truthy(title) { title.clone() } else { "Untitled playlist".into() };
        Ok(json!({
            "loadType": "playlist",
            "data": {"info": {"name": name, "selectedTrack": 0}, "pluginInfo": {}, "tracks": tracks}
        }))
    }

    async fn stream(&self, app: &App, identifier: &str) -> Loaded {
        let id = self.id();
        let track_url = format!("https://api.soundcloud.com/tracks/{identifier}");
        let call = Call::get(format!("{API}/resolve?{}", query(&[("url", &track_url), ("client_id", &id)]))).http1();
        let reply = app.net.request(&call).await?;
        if reply.status != 200 {
            log_error("getTrackUrl failed", "undefined");
            return Ok(refusal(&format!("Status: {}", reply.status)));
        }
        let error = js::at(&reply.body, "errors.0");
        if js::truthy(error) {
            let message = js::at(error, "error_message").as_str().unwrap_or("Unknown error");
            log_error("API error", message);
            return Ok(refusal(message));
        }
        let result = self.transcoding(app, &reply.body).await?;
        if !js::truthy(js::at(&result, "exception")) {
            app.track_cache.set(&format!("soundcloud:{identifier}"), result.clone(), URL_LIFETIME_MS);
        }
        Ok(result)
    }

    async fn transcoding(&self, app: &App, body: &Value) -> Loaded {
        let mut list = js::at(body, "media.transcodings").as_array().cloned().unwrap_or_default();
        if list.is_empty() {
            for (field, quality) in [("hls_aac_160_url", "hq"), ("hls_aac_96_url", "sq")] {
                let url = js::at(body, field);
                if js::truthy(url) {
                    list.push(json!({"format": {"protocol": "hls", "mime_type": "audio/aac"}, "url": url, "quality": quality}));
                }
            }
        }
        if list.is_empty() {
            return Ok(refusal("No transcodings available"));
        }
        let text = |item: &Value, path: &str| js::at(item, path).as_str().unwrap_or_default().to_owned();
        let over = |item: &Value, protocol: &str| text(item, "format.protocol") == protocol;
        let mime = |item: &Value, name: &str| text(item, "format.mime_type").contains(name);
        let aac_hls = |item: &Value| over(item, "hls") && (mime(item, "aac") || mime(item, "mp4"));
        let high = |item: &Value| {
            text(item, "quality") == "hq" || text(item, "preset").contains("160") || text(item, "url").contains("160")
        };
        let selected = list
            .iter()
            .find(|item| over(item, "progressive") && mime(item, "mpeg"))
            .or_else(|| list.iter().find(|item| over(item, "progressive") && mime(item, "aac")))
            .or_else(|| list.iter().find(|item| aac_hls(item) && high(item)))
            .or_else(|| list.iter().find(|item| aac_hls(item)))
            .or_else(|| list.iter().find(|item| over(item, "progressive")))
            .or_else(|| list.iter().find(|item| over(item, "hls")))
            .unwrap_or(&list[0]);
        let address = text(selected, "url");
        if address.is_empty() {
            return Ok(refusal("No valid transcoding found"));
        }
        if mime(selected, "opus") {
            log!(
                "warn",
                "Sources",
                "Using Opus codec which may cause decoder issues (track: {})",
                js::to_text(js::at(body, "id"))
            );
        }
        let signed = format!("{address}?client_id={}", self.id());
        let reply = app.net.request(&Call::get(signed.as_str()).http1()).await?;
        let found = if reply.final_url != signed {
            Some(reply.final_url)
        } else if let Some(url) = js::at(&reply.body, "url").as_str().filter(|url| !url.is_empty()) {
            Some(url.to_owned())
        } else {
            (reply.status == 200).then_some(signed)
        };
        let Some(url) = found else {
            return Ok(refusal("Failed to resolve stream URL"));
        };
        if url.contains("cf-preview-media.sndcdn.com") || url.contains("/preview/") {
            return Ok(refusal("Track only has preview URL"));
        }
        let kind = text(selected, "format.mime_type").to_lowercase();
        let protocol = js::at(selected, "format.protocol").as_str().unwrap_or("progressive");
        let format = if kind.contains("mpeg") {
            "mp3"
        } else if kind.contains("aac") || kind.contains("mp4") {
            if protocol == "hls" { "aac_hls" } else { "m4a" }
        } else if kind.contains("opus") {
            "opus"
        } else {
            "arbitrary"
        };
        Ok(json!({"url": url, "protocol": protocol, "format": format, "additionalData": {"format": format}}))
    }
}

impl Source for SoundCloud {
    fn traits(&self) -> Traits {
        Traits {
            search_terms: &["scsearch"],
            patterns: vec![
                Regex::clone(regex!(r"^https?://(?:www\.|m\.)?soundcloud\.com/[^/\s]+/(?:sets/)?[^/\s?]+(\?.*)?$")),
                Regex::clone(regex!(
                    r"^https?://(?:www\.)?soundcloud\.com/search(?:/(sounds|people|albums|sets))?(?:\?|$)"
                )),
                Regex::clone(regex!(r"^https?://(?:www\.)?on\.soundcloud\.com/[A-Za-z0-9]+/?(?:\?.*)?$")),
            ],
            priority: 85,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, app: &'a App) -> Task<'a, bool> {
        async move {
            let configured = self.id();
            if !configured.is_empty() {
                log!("info", "Sources", "Loaded SoundCloud (clientId: {configured}) from config");
                return true;
            }
            if let Some(id) =
                app.credentials.get(CLIENT_KEY).as_ref().and_then(Value::as_str).filter(|id| !id.is_empty())
            {
                self.keep(id);
                log!("info", "Sources", "Loaded SoundCloud (clientId: {id}) from CredentialManager");
                return true;
            }
            self.find_client_id(app).await
        }
        .boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        self.search_kind(app, query, term).boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            let mut url = url.to_owned();
            if regex_is_match!(r"^https?://(?:www\.)?on\.soundcloud\.com/[A-Za-z0-9]+/?(?:\?.*)?$", &url) {
                match self.expand(app, &url).await {
                    Ok(Some(expanded)) => url = expanded,
                    Ok(None) => return Ok(problem("Failed to expand short URL")),
                    Err(reason) => {
                        log_error("Short URL expansion failed", &reason);
                        return Ok(problem(&reason));
                    }
                }
            }
            let search = regex_captures!(
                r"^https?://(?:www\.)?soundcloud\.com/search(?:/(sounds|people|albums|sets))?(?:\?|$)",
                &url
            );
            if let Some((_, kind)) = search {
                let text = Url::parse(&url)
                    .ok()
                    .and_then(|url| {
                        url.query_pairs().find(|(name, _)| name == "q").map(|(_, value)| value.into_owned())
                    })
                    .filter(|text| !text.is_empty());
                let kind = if kind.is_empty() { "all" } else { kind };
                return match text {
                    Some(text) => self.search_kind(app, &text, kind).await,
                    None => Ok(empty()),
                };
            }
            self.resolve_api(app, &url).await.or_else(|reason| {
                log_error("Resolve failed", &reason);
                Ok(problem(&reason))
            })
        }
        .boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            if request.protocol == "progressive" {
                return streams::fetch(app, Call::get(request.url).http1(), streams::any).await;
            }
            if request.protocol != "hls" {
                return Err(format!("Unsupported protocol: {}", request.protocol));
            }
            let (kind, segmented) = match js::at(request.data, "format").as_str() {
                Some("aac_hls") => ("fmp4-buffered", true),
                Some("mp3") => ("mp3", false),
                _ => ("mpegts", false),
            };
            let hls = Hls { url: request.url.to_owned(), segmented, start: request.start, ..Hls::default() };
            Ok(AudioStream::new(hls::open(app, hls), Some(kind.to_owned())))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, want: Want) -> Task<'a, Loaded> {
        async move {
            if track.identifier.is_empty() {
                return Ok(refusal("Invalid track info"));
            }
            let forced = want.itag.is_some_and(|itag| itag != 0.0);
            if !forced && let Some(cached) = app.track_cache.get(&format!("soundcloud:{}", track.identifier)) {
                let url = js::at(&cached, "url").as_str().unwrap_or_default();
                let expires =
                    regex_captures!("expires=([0-9]+)", url).and_then(|(_, seconds)| seconds.parse::<i64>().ok());
                if expires.unwrap_or_default() * 1000 > js::now_ms() + 5000 {
                    log!("debug", "Sources", "Using cached SoundCloud URL for {}", track.identifier);
                    return Ok(cached);
                }
            }
            self.stream(app, &track.identifier).await.or_else(|reason| {
                log_error("getTrackUrl exception", &reason);
                Ok(refusal(&reason))
            })
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_types_parse_like_the_original() {
        assert_eq!(parse_search("daft punk", "scsearch"), ("tracks", String::from("daft punk")));
        assert_eq!(parse_search("scsearch:sets: mix ", ""), ("playlists", String::from("mix")));
        assert_eq!(parse_search("time: the end", "scsearch"), ("tracks", String::from("time: the end")));
        assert_eq!(parse_search("x", "users"), ("users", String::from("x")));
    }

    #[test]
    fn client_ids_are_found_in_both_shapes() {
        let id = "a".repeat(32);
        assert_eq!(client_id_in(&format!("x?client_id={id}&y")), Some(id.as_str()));
        assert_eq!(client_id_in(&format!(r#"client_id:"{id}""#)), Some(id.as_str()));
        assert_eq!(client_id_in("client_id=short"), None);
    }
}
