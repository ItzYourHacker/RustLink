use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures_util::FutureExt;
use hmac::{Hmac, Mac};
use lazy_regex::{Lazy, Regex};
use serde_json::{Map, Value, json};
use sha1::Sha1;
use url::Url;

use super::{Audio, Loaded, Source, Task, Traits, Want, empty, found_tracks, info_of, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::matching;
use crate::net::{Call, Reply};
use crate::streams::{self, StreamRequest};
use crate::track::{self, TrackInfo};

static LINKS: Lazy<Vec<Regex>> = Lazy::new(|| {
    [
        r"(?i)https?://(?:www\.)?audiomack\.com/[^/]+/song/[^/]+(?:\?.*)?$",
        r"(?i)https?://(?:www\.)?audiomack\.com/[^/]+/album/[^/]+(?:\?.*)?$",
        r"(?i)https?://(?:www\.)?audiomack\.com/[^/]+/playlist/[^/]+(?:\?.*)?$",
        r"(?i)https?://(?:www\.)?audiomack\.com/[^/]+(?:/)?(?:\?.*)?$",
        r"(?i)https?://(?:www\.)?audiomack\.com/search(?:\?.*)?$",
    ]
    .iter()
    .filter_map(|pattern| Regex::new(pattern).ok())
    .collect()
});
const API: &str = "https://api.audiomack.com/v1";
const CONSUMER: &str = "audiomack-web";
const SECRET: &str = "bd8a07e9f23fbe9d808646b730f89b8e";
const FORMATS: &[&str] = &["aac", "flac", "flv", "m4a", "mp3", "ogg", "wav", "webm"];

pub struct Audiomack;

fn strict(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in js::encode_uri_component(value).chars() {
        match c {
            '!' | '\'' | '(' | ')' | '*' => out.push_str(&format!("%{:X}", u32::from(c))),
            c => out.push(c),
        }
    }
    out
}

fn signed_url(method: &str, url: &str, mut params: BTreeMap<&str, String>, nonce: String, time: i64) -> String {
    params.insert("oauth_consumer_key", CONSUMER.to_owned());
    params.insert("oauth_nonce", nonce);
    params.insert("oauth_signature_method", String::from("HMAC-SHA1"));
    params.insert("oauth_timestamp", time.to_string());
    params.insert("oauth_version", String::from("1.0"));
    let joined: Vec<String> = params.iter().map(|(key, value)| format!("{}={}", strict(key), strict(value))).collect();
    let joined = joined.join("&");
    let base = format!("{method}&{}&{}", strict(url), strict(&joined));
    let signature = Hmac::<Sha1>::new_from_slice(format!("{}&", strict(SECRET)).as_bytes())
        .map(|mut mac| {
            mac.update(base.as_bytes());
            STANDARD.encode(mac.finalize().into_bytes())
        })
        .unwrap_or_default();
    format!("{url}?{joined}&oauth_signature={}", strict(&signature))
}

async fn signed(app: &App, url: &str, params: BTreeMap<&str, String>) -> Result<Reply, String> {
    let nonce: String = rand::random::<[u8; 16]>().iter().map(|byte| format!("{byte:02x}")).collect();
    let url = signed_url("GET", url, params, nonce, js::now_ms() / 1000);
    app.net.request(&Call::get(url).http1()).await
}

fn usable(reply: &Reply) -> bool {
    !reply.failed() && js::truthy(&reply.body)
}

fn parsed(body: Value) -> Value {
    match body.as_str() {
        Some(text) => serde_json::from_str(text).unwrap_or_default(),
        None => body,
    }
}

fn unwrapped(json: &Value) -> &Value {
    let data = [&json["results"], &json["result"]].into_iter().find(|value| !value.is_null()).unwrap_or(json);
    match data {
        Value::Array(items) => items.first().unwrap_or(&Value::Null),
        data => data,
    }
}

fn format_of(url: &str) -> &'static str {
    let path = match Url::parse(url) {
        Ok(parsed) => parsed.path().to_owned(),
        Err(_) => url.split('?').next().unwrap_or_default().to_owned(),
    };
    let extension = path.rsplit_once('.').map(|(_, extension)| extension.to_lowercase()).unwrap_or_default();
    if extension == "mp4" {
        return "m4a";
    }
    FORMATS.iter().find(|format| **format == extension).copied().unwrap_or("m4a")
}

fn failed(message: &str, severity: &str, cause: Option<&str>) -> Value {
    super::failure(message, severity, cause)
}

fn present<'a>(values: impl IntoIterator<Item = &'a Value>) -> &'a Value {
    values.into_iter().find(|value| !value.is_null()).unwrap_or(&Value::Null)
}

fn build(item: &Value, link: Option<&str>) -> Result<Option<Value>, String> {
    let id = &item["id"];
    if id.is_null() || id == "" {
        return Ok(None);
    }
    let trimmed = |value: &Value| value.as_str().map(js::trim).filter(|text| !text.is_empty()).map(str::to_owned);
    let author = trimmed(&item["artist"]).or_else(|| trimmed(js::at(item, "uploader.name")));
    let duration = match &item["duration"] {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => js::parse_int(text).map(|seconds| seconds as f64),
        _ => None,
    };
    let uri = match link {
        Some(link) => link.to_owned(),
        None => {
            let uploader =
                present([js::at(item, "uploader.url_slug"), &item["uploader_url_slug"], &item["artist_slug"]]);
            let uploader = if uploader.is_null() { String::from("unknown") } else { js::to_text(uploader) };
            let song = present([&item["url_slug"], &item["slug"]]);
            let song = if song.is_null() { String::new() } else { js::to_text(song) };
            format!("https://audiomack.com/{uploader}/song/{song}")
        }
    };
    let info = json!({
        "identifier": js::to_text(id),
        "title": trimmed(&item["title"]).unwrap_or_else(|| String::from("Unknown Title")),
        "author": author.unwrap_or_else(|| String::from("Unknown Artist")),
        "length": track::number(duration.unwrap_or_default() * 1000.0),
        "sourceName": "audiomack",
        "artworkUrl": present([&item["image"], &item["image_base"]]),
        "uri": uri,
        "isStream": false,
        "isSeekable": true,
        "position": 0,
        "isrc": item["isrc"],
        "details": []
    });
    track_of(info, json!({})).map(Some)
}

fn candidate(track: &&Value) -> bool {
    let info = &track["info"];
    track["encoded"].is_string()
        && ["identifier", "title", "author", "uri", "sourceName"].iter().all(|key| info[*key].is_string())
        && info["length"].is_number()
}

impl Audiomack {
    async fn find(&self, app: &App, query: &str) -> Loaded {
        let params = BTreeMap::from([
            ("q", query.to_owned()),
            ("limit", String::from("20")),
            ("show", String::from("music")),
            ("sort", String::from("popular")),
            ("page", String::from("1")),
            ("section", String::from("/search")),
        ]);
        let reply = signed(app, &format!("{API}/search"), params).await?;
        if !usable(&reply) {
            let status = format!("Audiomack search returned an invalid status: {}", reply.status);
            let message = reply.error.unwrap_or(status);
            log!("error", "Sources", "[Audiomack] API search failed: {message}");
            return Ok(failed(&message, "common", None));
        }
        let body = parsed(reply.body);
        let Some(results) = body["results"].as_array() else { return Ok(empty()) };
        let songs = results.iter().filter(|item| item["type"] == "song" && !item["id"].is_null());
        let tracks = songs.filter_map(|item| build(item, None).transpose()).collect::<Result<Vec<_>, _>>()?;
        Ok(if tracks.is_empty() { empty() } else { json!({"loadType": "search", "data": tracks}) })
    }

    async fn song(&self, app: &App, api: &str, section: &str, url: &str) -> Loaded {
        let params = BTreeMap::from([("section", section.to_owned())]);
        let reply = signed(app, api, params).await?;
        if !usable(&reply) {
            let fallback = || String::from("Failed to fetch track details from Audiomack API.");
            return Ok(failed(&reply.error.unwrap_or_else(fallback), "common", None));
        }
        let body = parsed(reply.body);
        Ok(match build(unwrapped(&body), Some(url))? {
            Some(track) => json!({"loadType": "track", "data": track}),
            None => failed("Track not found or invalid response.", "common", None),
        })
    }

    async fn direct(&self, app: &App, track: &TrackInfo) -> Loaded {
        let section = track.uri.as_deref().and_then(|uri| Url::parse(uri).ok()).map(|url| url.path().to_owned());
        let params = BTreeMap::from([
            ("environment", String::from("desktop-web")),
            ("hq", String::from("true")),
            ("section", section.filter(|path| !path.is_empty()).unwrap_or_else(|| String::from("/search"))),
        ]);
        let reply = signed(app, &format!("{API}/music/play/{}", track.identifier), params).await?;
        let broken = |message: &str| Ok(failed(message, "fault", Some("StreamLink")));
        if !usable(&reply) {
            return broken(reply.error.as_deref().unwrap_or("Failed to get playback URL from Audiomack API"));
        }
        let body = parsed(reply.body);
        let data = unwrapped(&body);
        if !js::truthy(data) {
            return broken("Invalid response from Audiomack API");
        }
        let names = ["signedUrl", "signed_url", "url", "streamUrl", "stream_url"];
        let url = present(names.iter().map(|name| &data[*name]));
        let Some(url) = url.as_str().filter(|url| !url.is_empty()) else {
            return broken("Invalid or missing streaming URL in response");
        };
        Ok(json!({"url": url, "protocol": "https", "format": format_of(url)}))
    }

    async fn stream(&self, app: &App, track: &TrackInfo) -> Loaded {
        if track.identifier.is_empty() {
            return Ok(failed("Track identifier (numeric ID) missing", "fault", Some("StreamLink")));
        }
        match self.direct(app, track).await {
            Ok(result) => return Ok(result),
            Err(reason) => log!(
                "warn",
                "Audiomack",
                "Direct stream failed for {}: {reason}. Falling back to default search.",
                track.title
            ),
        }
        let found = app.sources.search_with_default(app, &format!("{} {}", track.title, track.author)).await;
        let tracks: Vec<Value> = found_tracks(&found).iter().filter(candidate).cloned().collect();
        let Some(best) = matching::best(&tracks, track, &matching::Options::default()) else {
            return Ok(failed("No suitable alternative found.", "fault", Some("StreamLink")));
        };
        let stream = app.sources.track_url(app, &info_of(&best["info"]), Want::default(), false).await?;
        let mut result = Map::from_iter([(String::from("newTrack"), best.clone())]);
        if let Value::Object(stream) = stream {
            result.extend(stream);
        }
        Ok(Value::Object(result))
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        let Ok(parsed) = Url::parse(url) else { return Ok(failed("Invalid Audiomack URL.", "common", None)) };
        let parts: Vec<&str> = parsed.path().split('/').filter(|part| !part.is_empty()).collect();
        let [artist, "song", song @ ..] = parts.as_slice() else {
            return Ok(failed("Only single song URLs are currently supported.", "common", None));
        };
        if song.is_empty() {
            return Ok(failed("Only single song URLs are currently supported.", "common", None));
        }
        let api = format!("{API}/music/song/{artist}/{}", song.join("/"));
        self.song(app, &api, parsed.path(), url)
            .await
            .or_else(|reason| Ok(failed(&format!("Failed to resolve track: {reason}"), "common", None)))
    }
}

impl Source for Audiomack {
    fn traits(&self) -> Traits {
        Traits { search_terms: &["admsearch", "audiomack"], patterns: LINKS.clone(), priority: 40, ..Traits::default() }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async {
            log!("info", "Sources", "Loaded Audiomack source (official public API).");
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move {
            log!("debug", "Sources", "Searching Audiomack for: \"{query}\"");
            self.find(app, query).await.or_else(|reason| {
                log!("error", "Sources", "[Audiomack] search error: {reason}");
                Ok(failed("Failed to search.", "common", None))
            })
        }
        .boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move { self.load(app, url).await }.boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let mut call = Call::get(request.url).http1();
            for (name, value) in js::at(request.data, "headers").as_object().into_iter().flatten() {
                call = call.header(name, js::to_text(value));
            }
            Ok(streams::fetch(app, call, streams::any).await?.typed(format_of(request.url)))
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
    fn requests_are_signed_like_the_original() {
        let params = BTreeMap::from([("q", String::from("a b!*'()")), ("section", String::from("/search"))]);
        let url = signed_url("GET", "https://api.audiomack.com/v1/search", params, String::from("00ff"), 1700000000);
        assert_eq!(
            url,
            "https://api.audiomack.com/v1/search?oauth_consumer_key=audiomack-web&oauth_nonce=00ff&oauth_signature_method=HMAC-SHA1&oauth_timestamp=1700000000&oauth_version=1.0&q=a%20b%21%2A%27%28%29&section=%2Fsearch&oauth_signature=w%2F14GFxqhlvgb3YbFGZk%2FN13mhI%3D"
        );
    }
}
