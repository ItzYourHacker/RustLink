use std::collections::HashSet;
use std::sync::RwLock;

use futures_util::FutureExt;
use http::Method;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures, regex_replace, regex_replace_all};
use serde_json::{Map, Value, json};
use url::form_urlencoded::Serializer;

use super::{Audio, Loaded, Source, Task, Traits, Want, empty, found_tracks, info_of, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::matching;
use crate::net::{Call, Payload};
use crate::streams::{self, StreamRequest};
use crate::track::{self, TrackInfo};

static AUDIO: Lazy<Regex> = lazy_regex!(r"^https?://(?:www\.)?instagram\.com/reels/audio/([0-9]+)");
static POST: Lazy<Regex> = lazy_regex!(r"^https?://(?:www\.)?instagram\.com/p/([A-Za-z0-9_-]+)");
static REEL: Lazy<Regex> = lazy_regex!(r"^https?://(?:www\.)?instagram\.com/(?:reels?|reel)/([A-Za-z0-9_-]+)");
const HOME: &str = "https://www.instagram.com/";
const ALPHABET: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/108.0.0.0 Safari/537.36";
const AUDIO_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/150.0.0.0 Safari/537.36";
const CACHE_KEY: &str = "instagram_api_config";
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const IGNORED: &[&str] = &["official", "audio", "video", "lyrics", "lyric", "prod", "version", "music"];

#[derive(Clone)]
struct Parameters {
    csrf: String,
    app: String,
    lsd: String,
    document: String,
}

impl Default for Parameters {
    fn default() -> Self {
        Self {
            csrf: String::new(),
            app: String::new(),
            lsd: String::new(),
            document: String::from("10015901848480474"),
        }
    }
}

#[derive(Default)]
pub struct Instagram {
    parameters: RwLock<Parameters>,
}

struct Media {
    url: String,
    author: String,
    length: f64,
    thumbnail: String,
    title: String,
    description: String,
    query: String,
}

struct Problem {
    message: String,
    severity: &'static str,
}

type Fetched = Result<Media, Problem>;

enum Link<'a> {
    Audio(&'a str),
    Post(&'a str, &'static str),
}

fn problem(message: impl Into<String>, severity: &'static str) -> Problem {
    Problem { message: message.into(), severity }
}

fn link(url: &str) -> Option<Link<'_>> {
    let first = |regex: &Regex| regex.captures(url).and_then(|found| found.get(1)).map(|id| id.as_str());
    if let Some(id) = first(&AUDIO) {
        return Some(Link::Audio(id));
    }
    let id = first(&POST).or_else(|| first(&REEL))?;
    let segment = if url.contains("/reel/") || url.contains("/reels/") { "reel" } else { "p" };
    Some(Link::Post(id, segment))
}

fn text(value: &Value) -> Option<String> {
    value.as_str().filter(|text| !text.is_empty()).map(str::to_owned)
}

fn or(value: &Value, otherwise: &str) -> String {
    text(value).unwrap_or_else(|| otherwise.to_owned())
}

fn failure(message: &str, severity: &str, cause: &str) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": severity, "cause": cause}})
}

fn refused(message: &str, severity: &str, cause: Option<&str>) -> Value {
    let mut exception = Map::new();
    exception.insert(String::from("message"), message.into());
    exception.insert(String::from("severity"), severity.into());
    if let Some(cause) = cause {
        exception.insert(String::from("cause"), cause.into());
    }
    json!({"exception": exception})
}

fn code_point(digits: &str, radix: u32) -> String {
    u32::from_str_radix(digits, radix).ok().and_then(char::from_u32).map(String::from).unwrap_or_default()
}

fn entities(value: &str) -> String {
    let value = regex_replace_all!("&#x([0-9a-fA-F]+);", value, |_, hex: &str| code_point(hex, 16));
    let value = regex_replace_all!("&#([0-9]+);", &value, |_, digits: &str| code_point(digits, 10));
    js::trim(&value.replace("&#39;", "'").replace("&nbsp;", " ")).to_owned()
}

fn meta(html: &str, property: &str) -> Option<String> {
    let patterns = [
        format!(r#"(?i)<meta[^>]+property=["']{property}["'][^>]+content=["']([^"']+)["']"#),
        format!(r#"(?i)<meta[^>]+content=["']([^"']+)["'][^>]+property=["']{property}["']"#),
    ];
    let found = patterns.iter().find_map(|pattern| {
        let pattern = Regex::new(pattern).ok()?;
        Some(pattern.captures(html)?.get(1)?.as_str().to_owned())
    })?;
    Some(entities(&found)).filter(|value| !value.is_empty())
}

fn described(og_title: &str, description: &str) -> (String, String, String) {
    let normalized = regex_replace!(r"\s+on Instagram$"i, og_title, "");
    let normalized = js::trim(&normalized);
    let filled = |text: &str| Some(js::trim(text).to_owned()).filter(|text| !text.is_empty());
    let (mut author, mut title) = match normalized.split_once(" | ") {
        Some((author, title)) => (filled(author), filled(title)),
        None => (None, None),
    };
    if (author.is_none() || title.is_none())
        && !description.is_empty()
        && let Some((_, first, second)) =
            regex_captures!("Listen to (.+?) on Instagram and watch reels using (.+?) audio"i, description)
    {
        author = author.or_else(|| filled(first));
        title = title.or_else(|| filled(second));
    }
    let shown = title
        .clone()
        .or_else(|| Some(normalized.to_owned()).filter(|text| !text.is_empty()))
        .unwrap_or_else(|| String::from("Instagram Audio"));
    let query: Vec<String> = [author.clone(), title].into_iter().flatten().collect();
    let query = js::trim(&query.join(" ")).to_owned();
    let query = if query.is_empty() { shown.clone() } else { query };
    (author.unwrap_or_else(|| String::from("User Unknown")), shown, query)
}

fn normal(value: &str) -> String {
    let value = value.to_lowercase();
    let value = regex_replace_all!(r"[|()\[\]{}]", &value, " ");
    let value = regex_replace_all!(r"feat\.?", &value, " ");
    let value = regex_replace_all!(r"ft\.?", &value, " ");
    let value = regex_replace_all!(r"[^\p{L}\p{N}\s-]", &value, " ");
    js::trim(&regex_replace_all!(r"\s+", &value, " ")).to_owned()
}

fn tokens(value: &str) -> Vec<String> {
    normal(value)
        .split(' ')
        .filter(|token| token.chars().count() > 1 && !IGNORED.contains(token))
        .map(str::to_owned)
        .collect()
}

fn acceptable(original: &TrackInfo, candidate: &Value) -> bool {
    if !js::truthy(candidate) {
        return false;
    }
    let field = |key: &str| if js::truthy(&candidate[key]) { js::to_text(&candidate[key]) } else { String::new() };
    let found = normal(&format!("{} {}", field("title"), field("author")));
    let titles = tokens(&original.title);
    let matched = titles.iter().filter(|token| found.contains(token.as_str())).count();
    if !titles.is_empty() && matched < titles.len().div_ceil(2).max(1) {
        return false;
    }
    let authors = match original.author.as_str() {
        "" | "User Unknown" => Vec::new(),
        author => tokens(author),
    };
    authors.is_empty() || authors.iter().any(|token| found.contains(token.as_str()))
}

fn shortcode_of(media: &str) -> Option<String> {
    let digits = media.split('_').next().unwrap_or_default();
    let mut number: u128 = digits.parse().ok().filter(|number| *number > 0)?;
    let mut code = Vec::new();
    while number > 0 {
        code.push(ALPHABET.chars().nth((number % 64) as usize)?);
        number /= 64;
    }
    Some(code.into_iter().rev().collect())
}

fn media_id(shortcode: &str) -> String {
    let mut digits = vec![0_u32];
    for c in shortcode.chars() {
        let Some(value) = ALPHABET.find(c) else { continue };
        let mut carry = value as u32;
        for digit in &mut digits {
            let next = *digit * 64 + carry;
            *digit = next % 10;
            carry = next / 10;
        }
        while carry > 0 {
            digits.push(carry % 10);
            carry /= 10;
        }
    }
    digits.iter().rev().filter_map(|digit| char::from_digit(*digit, 10)).collect()
}

fn form(pairs: &[(&str, &str)]) -> String {
    let mut out = Serializer::new(String::new());
    out.extend_pairs(pairs);
    out.finish()
}

fn media_of(url: String, author: String, length: f64, thumbnail: String, title: String) -> Media {
    Media { url, author, length, thumbnail, title, description: String::new(), query: String::new() }
}

fn from_clips(body: &Value, shortcode: &str) -> Option<Media> {
    let edges = body["data"]["xdt_api__v1__clips__clips_on_logged_out_connection_v2"]["edges"].as_array()?;
    let media = edges.iter().map(|edge| &edge["node"]["media"]).find(|media| media["code"] == shortcode)?;
    if media["media_type"] != 2 {
        return None;
    }
    let first_url = |list: &Value| list.as_array()?.iter().find_map(|entry| entry["url"].as_str()).map(str::to_owned);
    let url = first_url(&media["video_versions"]).filter(|url| !url.is_empty())?;
    let manifest = media["video_dash_manifest"].as_str().unwrap_or_default();
    let seconds = regex_captures!(r#"mediaPresentationDuration="PT([0-9.]+)S""#, manifest)
        .map_or(0.0, |(_, seconds)| js::parse_number(seconds));
    Some(media_of(
        url,
        or(&media["user"]["username"], "User Unknown"),
        js::round(seconds * 1000.0),
        first_url(&media["image_versions2"]["candidates"]).unwrap_or_default(),
        or(&media["caption"]["text"], "Instagram Video"),
    ))
}

fn from_graph(body: &Value) -> Result<Fetched, String> {
    if !js::truthy(&body["data"]) {
        return Ok(Err(problem("Invalid data structure in GraphQL JSON response", "fault")));
    }
    let media = match body["data"].get("xdt_shortcode_media") {
        Some(Value::Null) => {
            return Ok(Err(problem("Media not found or unavailable (private/deleted?).", "common")));
        }
        Some(media) => media,
        None => return Err(String::from("Cannot read properties of undefined (reading 'is_video')")),
    };
    let video = if js::truthy(&media["is_video"]) {
        Some(media)
    } else if media["__typename"] == "XDTGraphSidecar" {
        let edges = media["edge_sidecar_to_children"]["edges"].as_array();
        edges.into_iter().flatten().map(|edge| &edge["node"]).find(|node| js::truthy(&node["is_video"]))
    } else {
        None
    };
    let Some(video) = video else { return Ok(Err(problem("This post does not contain a video.", "common"))) };
    let Some(url) = text(&video["video_url"]) else {
        return Ok(Err(problem("Video URL not found in API response.", "common")));
    };
    let thumbnail = text(&video["display_url"]).or_else(|| text(&media["display_url"]));
    Ok(Ok(media_of(
        url,
        or(&media["owner"]["username"], "User Unknown"),
        video["video_duration"].as_f64().unwrap_or_default() * 1000.0,
        thumbnail.unwrap_or_default(),
        or(&media["edge_media_to_caption"]["edges"][0]["node"]["text"], "Instagram Video"),
    )))
}

fn from_audio(body: &Value) -> Fetched {
    let payload = if js::truthy(&body["payload"]) {
        &body["payload"]
    } else if js::truthy(&body["metadata"]) {
        body
    } else {
        let message = "Invalid data structure in Audio API JSON response (no payload or metadata)";
        return Err(problem(message, "fault"));
    };
    let metadata = &payload["metadata"];
    let original = &metadata["original_sound_info"];
    let audio = if js::truthy(original) {
        let artist = &original["ig_artist"];
        media_of(
            or(&original["progressive_download_url"], ""),
            or(&artist["username"], "User Unknown"),
            original["duration_in_ms"].as_f64().unwrap_or_default(),
            or(&artist["profile_pic_url"], ""),
            or(&original["original_audio_title"], "Instagram Audio"),
        )
    } else {
        let listed = &payload["items"][0]["media"]["clips_metadata"]["music_info"];
        let music = if js::truthy(&metadata["music_info"]) { &metadata["music_info"] } else { listed };
        if !js::truthy(music) {
            return Err(problem("Audio information not found in API response.", "common"));
        }
        let asset = &music["music_asset_info"];
        let progressive = text(&asset["fast_start_progressive_download_url"])
            .or_else(|| text(&music["progressive_download_url"]))
            .or_else(|| {
                let manifest = text(&music["music_consumption_info"]["dash_manifest"])?;
                let (_, url) = regex_captures!("<BaseURL>(.*?)</BaseURL>", &manifest)?;
                Some(url.replace("&amp;", "&"))
            });
        media_of(
            progressive.unwrap_or_default(),
            text(&asset["display_artist"]).unwrap_or_else(|| or(&asset["artist_name"], "User Unknown")),
            asset["duration_in_ms"].as_f64().unwrap_or_default(),
            text(&asset["cover_artwork_uri"]).unwrap_or_else(|| or(&music["cover_artwork_thumbnail_uri"], "")),
            or(&asset["title"], "Instagram Audio"),
        )
    };
    if audio.url.is_empty() {
        return Err(problem("Audio download URL not found in API response.", "common"));
    }
    Ok(audio)
}

fn build(media: &Media, url: &str, identifier: &str) -> Loaded {
    let title = if media.title.is_empty() { "Instagram Content" } else { &media.title };
    let length = if media.length == 0.0 { -1.0 } else { media.length };
    let info = json!({
        "identifier": identifier,
        "title": title,
        "author": media.author,
        "length": track::number(length),
        "sourceName": "instagram",
        "artworkUrl": Some(&media.thumbnail).filter(|thumbnail| !thumbnail.is_empty()),
        "uri": url,
        "isStream": false,
        "isSeekable": true,
        "position": 0,
        "isrc": null
    });
    let description = Some(&media.description).filter(|description| !description.is_empty());
    track_of(info, json!({"description": description}))
}

impl Instagram {
    fn parameters(&self) -> Parameters {
        self.parameters.read().map(|held| held.clone()).unwrap_or_default()
    }

    async fn scrape(&self, app: &App) -> Result<Option<Parameters>, String> {
        let reply = app.net.request(&Call::get(HOME).header("User-Agent", AGENT)).await?;
        let Some(body) = reply.body.as_str().filter(|_| reply.status == 200) else {
            return Err(format!("Failed to fetch Instagram homepage (Status: {})", reply.status));
        };
        let csrf = regex_captures!(r#""csrf_token":"(.*?)""#, body);
        let id = regex_captures!(r#""appId":"(.*?)""#, body);
        let lsd = regex_captures!(r#""LSD",\[\],\{"token":"(.*?)"\},"#, body)
            .filter(|(_, token)| !token.is_empty())
            .or_else(|| regex_captures!(r#"name="lsd" value="(.*?)""#, body));
        let value = |found: Option<(&str, &str)>| found.map(|(_, value)| value.to_owned()).filter(|v| !v.is_empty());
        let (Some(csrf), Some(id), Some(lsd)) = (value(csrf), value(id), value(lsd)) else { return Ok(None) };
        let mut parameters = Parameters { csrf, app: id, lsd, ..Parameters::default() };
        if let Some(document) = value(regex_captures!(r#""PostPage",\[\],"([0-9]+)","#, body)) {
            parameters.document = document;
        }
        Ok(Some(parameters))
    }

    async fn prepare(&self, app: &App) -> bool {
        let store = |parameters: Parameters| {
            if let Ok(mut held) = self.parameters.write() {
                *held = parameters;
            }
        };
        if let Some(cached) = app.credentials.get(CACHE_KEY).filter(js::truthy) {
            let fallback = Parameters::default();
            store(Parameters {
                csrf: or(&cached["csrfToken"], ""),
                app: or(&cached["igAppId"], ""),
                lsd: or(&cached["fbLsd"], ""),
                document: or(&cached["docId_post"], &fallback.document),
            });
            log!("info", "Sources", "Loaded Instagram parameters from CredentialManager.");
            return true;
        }
        match self.scrape(app).await {
            Ok(Some(parameters)) => {
                let cached = json!({
                    "csrfToken": parameters.csrf,
                    "igAppId": parameters.app,
                    "fbLsd": parameters.lsd,
                    "docId_post": parameters.document
                });
                app.credentials.set(CACHE_KEY, cached, DAY_MS);
                store(parameters);
                true
            }
            Ok(None) => {
                log!(
                    "error",
                    "Sources",
                    "Could not fetch all required Instagram parameters (CSRF, AppID, LSD). Source will be unavailable."
                );
                false
            }
            Err(reason) => {
                log!("error", "Sources", "Instagram setup failed: {reason}. Source will be unavailable.");
                false
            }
        }
    }

    fn api_call(&self, url: &str, name: &str, agent: &str, referer: String, body: String) -> Call {
        let parameters = self.parameters();
        let mut call = Call::new(Method::POST, url)
            .header("Accept", "*/*")
            .header("Accept-Language", "en-US,en;q=0.9")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("X-FB-Friendly-Name", name)
            .header("X-CSRFToken", parameters.csrf)
            .header("X-IG-App-ID", parameters.app)
            .header("X-FB-LSD", parameters.lsd)
            .header("X-ASBD-ID", "129477")
            .header("Sec-Fetch-Site", "same-origin")
            .header("User-Agent", agent)
            .header("Origin", "https://www.instagram.com")
            .header("Referer", referer)
            .plain()
            .http1();
        call.payload = Payload::Text(body);
        call
    }

    async fn clips(&self, app: &App, shortcode: &str) -> Option<Media> {
        let variables = js::stringify(&json!({
            "data": {"chaining_mode": "same_author", "clips_media_id": media_id(shortcode)},
            "__relay_internal__pv__PolarisReelsRecoDebugOverlayEnabledrelayprovider": false,
            "__relay_internal__pv__PolarisShortDramaEnabledrelayprovider": false
        }));
        let query = form(&[("doc_id", "27695069083459414"), ("variables", &variables)]);
        let url = format!("{HOME}graphql/query/?{query}");
        let reply = app.net.request(&Call::get(url)).await.ok().filter(|reply| !reply.failed())?;
        let body = match reply.body.as_str() {
            Some(text) => serde_json::from_str(text).ok()?,
            None => reply.body,
        };
        from_clips(&body, shortcode)
    }

    async fn graph(&self, app: &App, shortcode: &str, segment: &str) -> Result<Fetched, String> {
        let variables = js::stringify(&json!({
            "shortcode": shortcode,
            "fetch_comment_count": "null",
            "fetch_related_profile_media_count": "null",
            "parent_comment_count": "null",
            "child_comment_count": "null",
            "fetch_like_count": "null",
            "fetch_tagged_user_count": "null",
            "fetch_preview_comment_count": "null",
            "has_threaded_comments": "false",
            "hoisted_comment_id": "null",
            "hoisted_reply_id": "null"
        }));
        let parameters = self.parameters();
        let body = form(&[
            ("av", "0"),
            ("__user", "0"),
            ("__a", "1"),
            ("__req", "3"),
            ("dpr", "1"),
            ("__ccg", "UNKNOWN"),
            ("lsd", &parameters.lsd),
            ("jazoest", "2957"),
            ("doc_id", &parameters.document),
            ("variables", &variables),
            ("fb_api_req_friendly_name", "PolarisPostActionLoadPostQueryQuery"),
            ("fb_api_caller_class", "RelayModern"),
        ]);
        let call = self.api_call(
            "https://www.instagram.com/api/graphql",
            "PolarisPostActionLoadPostQueryQuery",
            AGENT,
            format!("{HOME}{segment}/{shortcode}/"),
            body,
        );
        let reply = match app.net.request(&call).await {
            Ok(reply) => reply,
            Err(reason) => {
                log!(
                    "error",
                    "Sources",
                    "Internal error during Instagram GraphQL request for postId {shortcode}: {reason}"
                );
                return Ok(Err(problem(format!("Internal error during GraphQL request: {reason}"), "fault")));
            }
        };
        if reply.failed() {
            let fallback = format!("GraphQL request failed with code {}", reply.status);
            return Ok(Err(problem(reply.error.unwrap_or(fallback), "fault")));
        }
        let body = match reply.body.as_str() {
            Some(text) => match serde_json::from_str(text) {
                Ok(body) => body,
                Err(_) => return Ok(Err(problem("Invalid JSON response from GraphQL", "fault"))),
            },
            None => reply.body,
        };
        from_graph(&body)
    }

    async fn audio(&self, app: &App, id: &str) -> Fetched {
        let parameters = self.parameters();
        let body = form(&[
            ("audio_cluster_id", id),
            ("lsd", &parameters.lsd),
            ("jazoest", "2957"),
            ("__user", "0"),
            ("__a", "1"),
        ]);
        let call = self.api_call(
            "https://www.instagram.com/api/v1/clips/music/",
            "PolarisClipsAudioRoute",
            AUDIO_AGENT,
            format!("{HOME}reels/audio/{id}/"),
            body,
        );
        let reply = app.net.request(&call).await.map_err(|reason| {
            log!("error", "Sources", "Internal error during Instagram Audio API request for audioId {id}: {reason}");
            problem(format!("Internal error during Audio API request: {reason}"), "fault")
        })?;
        if reply.failed() {
            let fallback = format!("Audio API request failed with code {}", reply.status);
            return Err(problem(reply.error.unwrap_or(fallback), "fault"));
        }
        let body = match reply.body.as_str() {
            Some(text) => serde_json::from_str(text.strip_prefix("for (;;);").unwrap_or(text))
                .map_err(|_| problem("Invalid JSON response from Audio API", "fault"))?,
            None => reply.body,
        };
        if !js::truthy(&body) {
            return Err(problem("Invalid data structure in Audio API JSON response", "fault"));
        }
        from_audio(&body)
    }

    async fn open_graph(&self, app: &App, id: &str) -> Fetched {
        let call = Call::get(format!("{HOME}reels/audio/{id}/"))
            .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
            .header("User-Agent", "facebookexternalhit/1.1")
            .plain();
        let reply = app
            .net
            .request(&call)
            .await
            .map_err(|reason| problem(format!("Failed to fetch Instagram audio page: {reason}"), "fault"))?;
        let Some(body) = reply.body.as_str().filter(|_| reply.status == 200) else {
            let message = format!("Failed to fetch Instagram audio page. Status: {}", reply.status);
            return Err(problem(message, "common"));
        };
        let (title, description) = (meta(body, "og:title"), meta(body, "og:description"));
        if title.is_none() && description.is_none() {
            return Err(problem("Instagram audio metadata not found in page HTML.", "common"));
        }
        let description = description.unwrap_or_default();
        let (author, title, query) = described(&title.unwrap_or_default(), &description);
        let thumbnail = meta(body, "og:image").unwrap_or_default();
        let mut media = media_of(String::new(), author, -1.0, thumbnail, title);
        media.description = description;
        media.query = query;
        Ok(media)
    }

    async fn post(&self, app: &App, id: &str, segment: &str) -> Result<Fetched, String> {
        match self.clips(app, id).await {
            Some(media) => Ok(Ok(media)),
            None => self.graph(app, id, segment).await,
        }
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        let Some(found) = link(url) else {
            return Ok(failure("Instagram post/reel/audio ID not found in URL", "common", "URLParsing"));
        };
        let (id, fetched) = match found {
            Link::Post(id, segment) => (id, self.post(app, id, segment).await?),
            Link::Audio(id) => (
                id,
                match self.audio(app, id).await {
                    Ok(media) => Ok(media),
                    Err(reason) => {
                        log!("debug", "Sources", "Instagram audio API fallback triggered for {id}: {}", reason.message);
                        self.open_graph(app, id).await
                    }
                },
            ),
        };
        Ok(match fetched {
            Ok(media) => json!({"loadType": "track", "data": build(&media, url, id)?}),
            Err(reason) if reason.message.contains("Media not found") => empty(),
            Err(reason) => failure(&reason.message, reason.severity, "APIRequest"),
        })
    }

    async fn mirror(&self, app: &App, track: &TrackInfo, preferred: &str) -> Result<Option<Value>, String> {
        let (title, author) = (&track.title, &track.author);
        let queries = [
            preferred.to_owned(),
            js::trim(&format!("{author} - {title}")).to_owned(),
            js::trim(&format!("\"{title}\" {author}")).to_owned(),
            js::trim(&format!("{title} {author}")).to_owned(),
            js::trim(&format!("{author} {title}")).to_owned(),
            title.clone(),
            author.clone(),
        ];
        let mut tried = HashSet::new();
        for query in queries.iter().filter(|query| !query.is_empty()) {
            if !tried.insert(query) {
                continue;
            }
            let found = app.sources.search_with_default(app, query).await;
            let matches: Vec<Value> = found_tracks(&found)
                .iter()
                .filter(|candidate| acceptable(track, &candidate["info"]))
                .cloned()
                .collect();
            let best = matching::best(&matches, track, &matching::Options::default()).or_else(|| matches.first());
            let Some(best) = best else {
                log!("debug", "Sources", "Rejected low-confidence mirror candidates for \"{query}\".");
                continue;
            };
            let stream = app.sources.track_url(app, &info_of(&best["info"]), Want::default(), false).await?;
            if !js::truthy(&stream["exception"]) {
                let mut result = Map::from_iter([(String::from("newTrack"), best.clone())]);
                if let Value::Object(stream) = stream {
                    result.extend(stream);
                }
                return Ok(Some(result.into()));
            }
        }
        Ok(None)
    }

    async fn stream(&self, app: &App, track: &TrackInfo) -> Loaded {
        let Some(found) = link(track.uri.as_deref().unwrap_or_default()) else {
            let message = "Instagram post/reel/audio ID not found in URL";
            return Ok(refused(message, "common", Some("URLParsing")));
        };
        let fetched = match found {
            Link::Post(id, segment) => self.post(app, id, segment).await?,
            Link::Audio(id) => match self.audio(app, id).await {
                Ok(media) => Ok(media),
                Err(_) => {
                    let mut wanted = track.clone();
                    let mut preferred = String::new();
                    if (track.title.is_empty() || track.title == "Instagram Audio" || track.author == "User Unknown")
                        && let Ok(found) = self.open_graph(app, id).await
                    {
                        wanted.title = found.title;
                        wanted.author = found.author;
                        preferred = found.query;
                    }
                    if let Some(result) = self.mirror(app, &wanted, &preferred).await? {
                        return Ok(result);
                    }
                    log!(
                        "warn",
                        "Sources",
                        "Instagram audio mirror failed for {id}: No playable mirror found for Instagram audio.."
                    );
                    return Ok(refused("Audio API request failed", "common", None));
                }
            },
        };
        Ok(match fetched {
            Ok(media) => {
                let protocol = if media.url.starts_with("https:") { "https" } else { "http" };
                json!({"url": media.url, "protocol": protocol, "format": "mp4"})
            }
            Err(reason) => refused(&reason.message, "fault", Some("StreamLink")),
        })
    }
}

impl Source for Instagram {
    fn traits(&self) -> Traits {
        Traits {
            patterns: vec![Regex::clone(&AUDIO), Regex::clone(&POST), Regex::clone(&REEL)],
            priority: 70,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, app: &'a App) -> Task<'a, bool> {
        async move { self.prepare(app).await }.boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move {
            if link(query).is_some() {
                return self.load(app, query).await;
            }
            if regex_captures!("^[0-9]{15,}(_[0-9]+)?$", query).is_some()
                && let Some(code) = shortcode_of(query)
            {
                return self.load(app, &format!("{HOME}p/{code}/")).await;
            }
            Ok(failure("No results found for the query.", "common", "NoResults"))
        }
        .boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move { self.load(app, url).await }.boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let referer =
                request.track.uri.as_deref().filter(|uri| !uri.is_empty()).unwrap_or("https://www.instagram.com/");
            let call = Call::get(request.url).header("User-Agent", AUDIO_AGENT).header("Referer", referer).http1();
            Ok(streams::fetch(app, call, streams::any).await?.typed("video/mp4"))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move { self.stream(app, track).await }.boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_names_convert_like_the_original() {
        assert_eq!(shortcode_of("123456789012345678_42"), Some(String::from("G2m0umMPNO")));
        assert_eq!(media_id("G2m0umMPNO"), "123456789012345678");
        let named = described("Some One | The Song on Instagram", "");
        assert_eq!(named, ("Some One".into(), "The Song".into(), "Some One The Song".into()));
        assert_eq!(entities("a &#x41;&#66;&nbsp;&amp; "), "a AB &amp;");
    }
}
