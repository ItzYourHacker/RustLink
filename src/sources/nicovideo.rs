use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures};
use serde_json::{Value, json};
use url::Url;
use url::form_urlencoded::Serializer;

use super::{Audio, Loaded, Source, Task, Traits, Want, empty, track_of};
use crate::app::App;
use crate::hls::{self, Hls};
use crate::js;
use crate::log;
use crate::net::{Call, Reply};
use crate::streams::{AudioStream, StreamRequest};
use crate::track::{self, TrackInfo};

static WATCH: Lazy<Regex> = lazy_regex!(r"^https?://(?:www\.)?nicovideo\.jp/watch/([A-Za-z0-9_]+)");
static SHORT: Lazy<Regex> = lazy_regex!(r"^https?://nico\.ms/([A-Za-z0-9_]+)");
const SITE: &str = "https://www.nicovideo.jp";
const QUALITIES: &[&str] = &["1080p", "720p", "480p", "360p", "144p"];
const CACHE_MS: i64 = 60 * 60 * 1000;

pub struct NicoVideo;

fn browsing(url: impl Into<String>, access_key: Option<&str>) -> Call {
    let call = Call::get(url)
        .header("User-Agent", "rustlink")
        .header("X-Request-With", SITE)
        .header("Referer", "https://www.nicovideo.jp/")
        .header("X-Frontend-Id", "6")
        .header("X-Frontend-Version", "0")
        .http1();
    match access_key {
        Some(key) => call.header("x-access-right-key", key),
        None => call,
    }
}

fn reason(reply: &Reply) -> String {
    reply.error.clone().unwrap_or_else(|| reply.status.to_string())
}

fn failed(message: &str, severity: &str) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": severity}})
}

fn duration_ms(duration: &str) -> f64 {
    let found = regex_captures!(r"PT(?:([0-9]+)H)?(?:([0-9]+)M)?(?:([0-9]+(?:\.[0-9]+)?)S)?", duration);
    let Some((_, hours, minutes, seconds)) = found else { return 0.0 };
    let number = |text: &str| js::parse_float(text).unwrap_or_default();
    js::round((number(hours) * 3600.0 + number(minutes) * 60.0 + number(seconds)) * 1000.0)
}

fn or(value: &Value, otherwise: &str) -> Value {
    if value.is_null() { otherwise.into() } else { value.clone() }
}

struct Listed<'a> {
    identifier: &'a Value,
    author: Value,
    length: f64,
    title: Value,
    uri: Value,
    artwork: &'a Value,
}

fn listed(item: Listed<'_>) -> Loaded {
    let info = json!({
        "identifier": item.identifier,
        "isSeekable": true,
        "author": item.author,
        "length": track::number(item.length),
        "isStream": false,
        "position": 0,
        "title": item.title,
        "uri": item.uri,
        "artworkUrl": item.artwork,
        "isrc": null,
        "sourceName": "nicovideo",
        "details": []
    });
    track_of(info, json!({}))
}

fn outputs(media: &Value) -> Vec<Value> {
    let list = |name: &str| media[name].as_array().into_iter().flatten();
    let mut top: (f64, Option<&Value>) = (-1.0, None);
    for audio in list("audios") {
        let quality = audio["qualityLevel"].as_f64().unwrap_or(f64::NAN);
        if js::truthy(&audio["isAvailable"]) && quality > top.0 {
            top = (quality, Some(&audio["id"]));
        }
    }
    let Some(audio) = top.1.filter(|id| js::truthy(id)) else { return Vec::new() };
    list("videos")
        .filter(|video| {
            video["label"].as_str().is_some_and(|label| QUALITIES.contains(&label)) && js::truthy(&video["isAvailable"])
        })
        .map(|video| json!([video["id"], audio]))
        .collect()
}

impl NicoVideo {
    async fn find(&self, app: &App, query: &str) -> Loaded {
        log!("debug", "NicoVideo", "Searching for: {query}");
        let params = Serializer::new(String::new())
            .append_pair("q", query)
            .append_pair("targets", "title,tags")
            .append_pair("fields", "contentId,title,owner,thumbnailUrl,duration")
            .append_pair("_sort", "-viewCounter")
            .append_pair("_context", "rustlink")
            .append_pair("_limit", "25")
            .finish();
        let url = format!("https://api.search.nicovideo.jp/api/v2/snapshot/video/contents/search?{params}");
        let reply = app.net.request(&Call::get(url).http1()).await?;
        if reply.failed() {
            return Ok(failed(&format!("Failed to search: {}", reason(&reply)), "fault"));
        }
        let mut tracks = Vec::new();
        for item in reply.body["data"].as_array().into_iter().flatten() {
            let id = &item["contentId"];
            tracks.push(listed(Listed {
                identifier: id,
                author: or(js::at(item, "owner.name"), "Unknown Artist"),
                length: item["duration"].as_f64().map_or(f64::NAN, |seconds| seconds * 1000.0),
                title: item["title"].clone(),
                uri: format!("{SITE}/watch/{}", js::to_text(id)).into(),
                artwork: &item["thumbnailUrl"],
            })?);
        }
        Ok(if tracks.is_empty() { empty() } else { json!({"loadType": "search", "data": tracks}) })
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        let found = WATCH.captures(url).or_else(|| SHORT.captures(url)).and_then(|found| found.get(1));
        let Some(id) = found else { return Ok(empty()) };
        let page = format!("{SITE}/watch/{}?responseType=json", id.as_str());
        let reply = app.net.request(&browsing(page, None)).await?;
        if reply.failed() {
            return Ok(failed(&format!("Failed to resolve URL: {}", reason(&reply)), "fault"));
        }
        let linked = js::at(&reply.body, "data.metadata.jsonLds").as_array();
        let video = linked.into_iter().flatten().find(|entry| entry["@type"] == "VideoObject");
        let watch = js::at(&reply.body, "data.response.client.watchId");
        let Some(video) = video.filter(|_| js::truthy(watch)) else {
            return Ok(failed("Could not extract video information.", "common"));
        };
        let uri = or(&video["@id"], &format!("{SITE}/watch/{}", js::to_text(watch)));
        let track = listed(Listed {
            identifier: watch,
            author: or(js::at(video, "author.name"), "Unknown Artist"),
            length: video["duration"].as_str().map_or(0.0, duration_ms),
            title: or(&video["name"], "Unknown Title"),
            uri,
            artwork: &video["thumbnailUrl"][0],
        })?;
        Ok(json!({"loadType": "track", "data": track}))
    }

    async fn stream(&self, app: &App, track: &TrackInfo, refresh: bool) -> Loaded {
        let key = format!("nicovideo:{}", track.identifier);
        if !refresh && let Some(cached) = app.track_cache.get(&key) {
            return Ok(cached);
        }
        let uri = track.uri.as_deref().unwrap_or_default();
        let reply = app.net.request(&browsing(format!("{uri}?responseType=json"), None)).await?;
        if reply.failed() {
            return Ok(failed(&format!("Failed to get track page: {}", reason(&reply)), "fault"));
        }
        let response = js::at(&reply.body, "data.response");
        if !js::truthy(response) {
            return Ok(failed("Failed to extract response data from page", "fault"));
        }
        let media = js::at(response, "media.domand");
        let watch = js::at(response, "client.watchTrackId");
        let access = &media["accessRightKey"];
        if !js::truthy(media) || !js::truthy(watch) || !js::truthy(access) {
            return Ok(failed("Failed to extract required DMC info for stream access", "fault"));
        }
        let url = format!(
            "https://nvapi.nicovideo.jp/v1/watch/{}/access-rights/hls?actionTrackId={}&__retry=1",
            track.identifier,
            js::encode_uri_component(&js::to_text(watch))
        );
        let mut call = browsing(url, Some(&js::to_text(access))).plain();
        call.method = http::Method::POST;
        call.payload = crate::net::Payload::Json(json!({"outputs": outputs(media)}));
        let reply = app.net.request(&call).await?;
        if reply.error.is_some() || reply.status != 201 {
            let message = format!("Failed to get stream access rights: {}", reason(&reply));
            return Ok(failed(&message, "fault"));
        }
        let cookies: Vec<&str> =
            reply.headers.get_all("set-cookie").iter().filter_map(|value| value.to_str().ok()).collect();
        let cookie = (!cookies.is_empty()).then(|| cookies.join("; "));
        let master = js::at(&reply.body, "data.contentUrl").as_str().filter(|url| !url.is_empty());
        let Some(master) = master.map(str::to_owned) else {
            return Ok(failed("Failed to extract master playlist URL", "fault"));
        };
        let call = Call::get(master.as_str()).header("Cookie", cookie.clone().unwrap_or_default()).http1();
        let reply = app.net.request(&call).await?;
        if reply.failed() {
            let message = format!("Failed to fetch master HLS playlist: {}", reason(&reply));
            return Ok(failed(&message, "fault"));
        }
        let Some(playlist) = reply.body.as_str() else {
            return Ok(failed("Master playlist response was not returned as text", "fault"));
        };
        let audio = playlist.split('\n').find(|line| line.starts_with("#EXT-X-MEDIA") && line.contains("TYPE=AUDIO"));
        let url = match audio {
            None => master,
            Some(line) => {
                let Some((_, target)) = regex_captures!(r#"URI="([^"]+)""#, line) else {
                    return Ok(failed("Could not parse audio URI from master playlist", "fault"));
                };
                let base = Url::parse(&master).map_err(|_| String::from("Invalid URL"))?;
                base.join(target).map_err(|_| String::from("Invalid URL"))?.into()
            }
        };
        let result = json!({"url": url, "protocol": "hls", "format": "aac", "additionalData": {"cookie": cookie}});
        app.track_cache.set(&key, result.clone(), CACHE_MS);
        Ok(result)
    }
}

impl Source for NicoVideo {
    fn traits(&self) -> Traits {
        Traits {
            search_terms: &["ncsearch", "nicovideo"],
            patterns: vec![Regex::clone(&WATCH), Regex::clone(&SHORT)],
            priority: 75,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async {
            log!("info", "Sources", "Loaded NicoVideo source.");
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move { self.find(app, query).await }.boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move { self.load(app, url).await }.boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            if request.protocol != "hls" {
                return Err(String::from("Unsupported protocol"));
            }
            let mut headers = browsing(request.url, None).headers;
            if let Some(cookie) = js::at(request.data, "cookie").as_str().filter(|cookie| !cookie.is_empty()) {
                headers.push((String::from("Cookie"), cookie.to_owned()));
            }
            let hls = Hls {
                url: request.url.to_owned(),
                headers,
                proxy: None,
                segmented: true,
                start: request.start,
                rewrite: None,
            };
            Ok(AudioStream::new(hls::open(app, hls), Some(String::from("fmp4"))))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, want: Want) -> Task<'a, Loaded> {
        async move {
            let refresh = want.itag.is_some_and(|itag| itag != 0.0);
            self.stream(app, track, refresh).await
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_and_outputs_follow_the_original() {
        assert_eq!(duration_ms("PT1H2M3.5S"), 3_723_500.0);
        assert_eq!(duration_ms("P1D"), 0.0);
        let media = json!({
            "audios": [{"id": "a1", "isAvailable": true, "qualityLevel": 1}, {"id": "a2", "isAvailable": true, "qualityLevel": 2}],
            "videos": [{"id": "v", "label": "720p", "isAvailable": true}, {"id": "w", "label": "8k", "isAvailable": true}]
        });
        assert_eq!(outputs(&media), [json!(["v", "a2"])]);
    }
}
