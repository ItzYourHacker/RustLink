use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures};
use serde_json::{Value, json};
use url::form_urlencoded::Serializer;

use super::{Audio, Loaded, Source, Task, Traits, Want, empty, exception, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::Call;
use crate::streams::{self, StreamRequest};
use crate::track::{self, TrackInfo};

static VIDEO: Lazy<Regex> = lazy_regex!(r"^https?://(?:www\.)?tiktok\.com/@[A-Za-z0-9_.-]+/video/([0-9]+)"i);
static SHORT: Lazy<Regex> = lazy_regex!(r"^https?://(?:www\.)?vm\.tiktok\.com/([A-Za-z0-9_-]+)"i);
static MOBILE: Lazy<Regex> = lazy_regex!(r"^https?://(?:www\.)?m\.tiktok\.com/([A-Za-z0-9_-]+)"i);
const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/147.0.0.0 Safari/537.36";
const API: &str = "https://www.tiktok.com/player/api/v1/items";

pub struct TikTok;

fn first_string(list: &Value) -> Option<&str> {
    list.as_array()?.iter().find_map(|value| value.as_str().filter(|text| !text.is_empty()))
}

fn video_id(url: &str) -> Option<&str> {
    regex_captures!("/video/([0-9]{15,})", url).map(|(_, id)| id)
}

fn failed(message: &str) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": "fault"}})
}

impl TikTok {
    async fn load(&self, app: &App, url: &str) -> Loaded {
        let Some(id) = video_id(url) else { return Ok(empty()) };
        let query = Serializer::new(String::new())
            .append_pair("item_ids", id)
            .append_pair("language", "en")
            .append_pair("aid", "1284")
            .append_pair("app_name", "tiktok_web")
            .append_pair("device_platform", "web_pc")
            .finish();
        let call = Call::get(format!("{API}?{query}"))
            .header("User-Agent", AGENT)
            .header("Referer", format!("https://www.tiktok.com/player/v1/{id}"))
            .header("Accept", "application/json, text/plain, */*")
            .http1();
        let reply = app.net.request(&call).await?;
        if let Some(reason) = &reply.error {
            return Ok(failed(&format!("TikTok API failed: {reason}")));
        }
        if reply.status != 200 {
            return Ok(failed(&format!("TikTok API failed: Status {}", reply.status)));
        }
        let body = match reply.body.as_str() {
            Some(text) => match serde_json::from_str(text) {
                Ok(body) => body,
                Err(_) => return Ok(failed("Invalid TikTok JSON")),
            },
            None => reply.body,
        };
        let item = js::at(&body, "items.0");
        if !js::truthy(item) {
            return Ok(empty());
        }
        let video = js::at(item, "video_info");
        let profile = js::at(video, "profiles.0.play_addr.url_list");
        let Some(direct) = first_string(profile).or_else(|| first_string(js::at(video, "url_list"))) else {
            return Ok(failed("No playback URL in TikTok response"));
        };
        let author = js::at(item, "author_info.nickname");
        let author = if js::truthy(author) { author.clone() } else { "TikTok User".into() };
        let description = js::to_text(js::at(item, "desc"));
        let title = js::at(item, "desc").as_str().map_or("", |_| description.split('#').next().unwrap_or_default());
        let title = Some(js::trim(title)).filter(|title| !title.is_empty()).unwrap_or("TikTok Video");
        let duration = js::at(video, "meta.duration").as_f64().unwrap_or_default();
        let length = match duration {
            seconds if seconds > 0.0 && seconds < 1000.0 => seconds * 1000.0,
            milliseconds if milliseconds > 0.0 => milliseconds,
            _ => -1.0,
        };
        let info = json!({
            "identifier": id,
            "isSeekable": true,
            "author": author,
            "length": track::number(length),
            "isStream": false,
            "position": 0,
            "title": title,
            "uri": url,
            "artworkUrl": first_string(js::at(video, "cover.url_list")),
            "isrc": null,
            "sourceName": "tiktok",
            "details": []
        });
        Ok(json!({"loadType": "track", "data": track_of(info, json!({"directUrl": direct, "videoId": id}))?}))
    }
}

impl Source for TikTok {
    fn traits(&self) -> Traits {
        Traits {
            patterns: vec![Regex::clone(&VIDEO), Regex::clone(&SHORT), Regex::clone(&MOBILE)],
            priority: 60,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async {
            log!("info", "Sources", "Loaded TikTok source.");
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, _app: &'a App, _query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async { Ok(empty()) }.boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            self.load(app, url).await.or_else(|reason| {
                log!("error", "TikTok", "Resolve failed: {reason}");
                Ok(failed(&reason))
            })
        }
        .boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let call =
                Call::get(request.url).header("User-Agent", AGENT).header("Referer", "https://www.tiktok.com/").http1();
            Ok(streams::fetch(app, call, streams::any).await?.typed("video/mp4"))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move {
            if let Some(uri) = track.uri.as_deref().filter(|uri| video_id(uri).is_some()) {
                let result = self.resolve(app, uri).await?;
                if let Some(url) = js::at(&result, "data.pluginInfo.directUrl").as_str() {
                    return Ok(json!({"url": url, "protocol": "https", "format": "mp4"}));
                }
            }
            Ok(exception("No playable URL for TikTok track", "fault"))
        }
        .boxed()
    }
}
