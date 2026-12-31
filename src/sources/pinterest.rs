use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex};
use serde_json::{Value, json};

use super::{Audio, Loaded, Source, Task, Traits, Want, empty, track_of};
use crate::app::App;
use crate::hls::{self, Hls};
use crate::js;
use crate::log;
use crate::net::Call;
use crate::streams::{self, AudioStream, StreamRequest};
use crate::track::{self, TrackInfo};

static PIN: Lazy<Regex> = lazy_regex!(
    r"https?://(?:[^/]+\.)?pinterest\.(?:com|fr|de|ch|jp|cl|ca|it|co\.uk|nz|ru|com\.au|at|pt|co\.kr|es|com\.mx|dk|ph|th|com\.uy|co|nl|info|kr|ie|vn|com\.vn|ec|mx|in|pe|co\.at|hu|co\.in|co\.nz|id|com\.ec|com\.py|tw|be|uk|com\.bo|com\.pe)/pin/(?:[A-Za-z0-9_-]+--)?([0-9]+)"i
);
const STREAM_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/150.0.0.0 Safari/537.36";
const PREFERRED: &[&str] = &["V_720P", "V_540P", "V_360P"];

pub struct Pinterest;

fn video_list(data: &Value) -> Option<&Value> {
    let direct = js::at(data, "videos.video_list");
    if js::truthy(direct) {
        return Some(direct);
    }
    let blocks = js::at(data, "story_pin_data.pages.0.blocks").as_array()?;
    blocks.iter().map(|block| js::at(block, "video.video_list")).find(|list| js::truthy(list))
}

fn preferred(list: &Value) -> Option<&Value> {
    let listed = PREFERRED.iter().map(|name| &list[*name]).find(|format| !format.is_null());
    listed.or_else(|| list.as_object()?.values().next()).filter(|format| !format.is_null())
}

fn playable(list: &Value) -> Option<&Value> {
    let named = PREFERRED.iter().map(|name| &list[*name]).find(|format| js::truthy(&format["url"]));
    named.or_else(|| {
        list.as_object()?
            .values()
            .find(|format| format["url"].as_str().is_some_and(|url| url.contains(".mp4") || url.contains(".m3u8")))
    })
}

fn artwork(images: &Value) -> Option<&str> {
    let url = |image: &'_ Value| image["url"].as_str().filter(|url| !url.is_empty()).is_some();
    let images = images.as_object()?;
    let chosen = images.get("orig").filter(|image| url(image)).or_else(|| images.values().find(|image| url(image)))?;
    chosen["url"].as_str()
}

fn named<'a>(data: &'a Value, paths: [&str; 2], otherwise: &str) -> Value {
    let found = paths.iter().map(|path| js::at(data, path)).find(|value| !value.is_null());
    found.map_or_else(|| otherwise.into(), |value: &'a Value| value.clone())
}

async fn pin(app: &App, id: &str) -> Result<Option<Value>, String> {
    let request = js::stringify(&json!({"options": {"field_set_key": "unauth_react_main_pin", "id": id}}));
    let url =
        format!("https://www.pinterest.com/resource/PinResource/get/?data={}", js::encode_uri_component(&request));
    let call = Call::get(url).header("X-Pinterest-PWS-Handler", "www/[username].js").http1();
    let reply = app.net.request(&call).await?;
    let data = js::at(&reply.body, "resource_response.data");
    Ok((reply.status == 200 && data.is_object()).then(|| data.clone()))
}

impl Pinterest {
    async fn load(&self, app: &App, id: &str) -> Loaded {
        let Some(data) = pin(app, id).await? else { return Ok(empty()) };
        let Some(format) = video_list(&data).and_then(preferred) else { return Ok(empty()) };
        let length = format["duration"].as_f64().map_or(0.0, js::round);
        let info = json!({
            "identifier": id,
            "isSeekable": true,
            "author": named(&data, ["closeup_attribution.full_name", "pinner.full_name"], "Unknown Artist"),
            "length": track::number(length),
            "isStream": false,
            "position": 0,
            "title": named(&data, ["title", "grid_title"], "Pinterest Video"),
            "uri": format!("https://www.pinterest.com/pin/{id}/"),
            "artworkUrl": artwork(&data["images"]),
            "isrc": null,
            "sourceName": "pinterest",
            "details": []
        });
        Ok(json!({"loadType": "track", "data": track_of(info, json!({}))?}))
    }

    async fn stream(&self, app: &App, id: &str) -> Loaded {
        let data = pin(app, id).await?.ok_or("Failed to fetch Pinterest video URL")?;
        let url = video_list(&data).and_then(playable).and_then(|format| format["url"].as_str());
        let url = url.filter(|url| !url.is_empty()).ok_or("No playable format found for Pinterest video")?;
        let protocol = if url.contains(".m3u8") { "hls" } else { "http" };
        Ok(json!({"url": url, "protocol": protocol, "format": "mp4"}))
    }
}

impl Source for Pinterest {
    fn traits(&self) -> Traits {
        Traits { patterns: vec![Regex::clone(&PIN)], priority: 100, ..Traits::default() }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async { true }.boxed()
    }

    fn search<'a>(&'a self, _app: &'a App, _query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async { Err(String::from("Source pinterest not found or does not support search")) }.boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            let Some(id) = PIN.captures(url).and_then(|found| found.get(1)) else { return Ok(empty()) };
            self.load(app, id.as_str()).await.or_else(|reason| {
                log!("error", "Pinterest", "Resolution failed: {reason}");
                Ok(json!({"loadType": "error", "exception": {"message": reason, "severity": "fault"}}))
            })
        }
        .boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let headers = vec![
                (String::from("User-Agent"), String::from(STREAM_AGENT)),
                (String::from("Accept"), String::from("*/*")),
            ];
            if request.protocol != "hls" && !request.url.contains(".m3u8") {
                let mut call = Call::get(request.url).http1();
                call.headers = headers;
                return Ok(streams::fetch(app, call, streams::any).await?.typed("mp4"));
            }
            let hls = Hls {
                url: request.url.to_owned(),
                headers,
                proxy: None,
                segmented: true,
                start: request.start,
                rewrite: None,
            };
            Ok(AudioStream::new(hls::open(app, hls), Some(String::from("mp4"))))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move {
            self.stream(app, &track.identifier)
                .await
                .inspect_err(|reason| log!("error", "Pinterest", "Failed to get track URL: {reason}"))
        }
        .boxed()
    }
}
