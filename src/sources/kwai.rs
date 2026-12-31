use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures};
use serde_json::{Value, json};

use super::{Audio, Loaded, Source, Task, Traits, Want, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::Call;
use crate::streams::{self, StreamRequest};
use crate::track::TrackInfo;

static VIDEO: Lazy<Regex> = lazy_regex!(r"^https?://(?:www\.)?kwai\.com/(?:@[A-Za-z0-9_-]+/)?video/([0-9]+)");
const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/150.0.0.0 Safari/537.36";

pub struct Kwai;

struct Video {
    author: String,
    title: String,
    length: i64,
    thumbnail: Option<String>,
    url: String,
}

fn unescaped(found: Option<(&str, &str)>) -> Option<String> {
    let (_, value) = found.filter(|(_, value)| !value.is_empty())?;
    Some(serde_json::from_str(&format!("\"{value}\"")).unwrap_or_else(|_| value.to_owned()))
}

fn entry<'a>(body: &'a str, id: &str) -> Option<&'a str> {
    let photo = body.find(&format!("photo_id_str:\"{id}\""))?;
    let start = body.get(..photo + 3).and_then(|head| head.rfind("]={")).map_or(2, |start| start + 3);
    let end = body[photo..].find("};").map_or(body.len().saturating_sub(1), |end| photo + end);
    Some(body.get(start..end).unwrap_or_default())
}

fn failed(message: &str, cause: &str) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": "fault", "cause": cause}})
}

impl Kwai {
    async fn video(&self, app: &App, id: &str) -> Result<Video, String> {
        let url = format!("https://www.kwai.com/video/{id}?responseType=json");
        let reply = app.net.request(&Call::get(url).header("User-Agent", AGENT).header("Accept", "*/*")).await?;
        if reply.status != 200 {
            return Err(format!("Request failed with code {}", reply.status));
        }
        let body = reply.body.as_str().filter(|body| !body.is_empty()).ok_or("Error fetching video info")?;
        let data = entry(body, id).ok_or("Video data not found in response")?;
        let url = unescaped(regex_captures!(r#"main_mv_urls:\[\{[^}]*url:"((?:\\.|[^"])*)""#, data))
            .filter(|url| !url.is_empty())
            .ok_or("Video URL not found in response")?;
        let author = unescaped(regex_captures!(r#"user_name:"((?:\\.|[^"])*)""#, data))
            .unwrap_or_else(|| String::from("Unknown"));
        let title = unescaped(regex_captures!(r#"caption:"((?:\\.|[^"])*)""#, data)).unwrap_or_else(|| {
            if author == "Unknown" { String::from("Kwai Video") } else { format!("Kwai - {author}") }
        });
        let length = regex_captures!(r"ext_params:\{[^}]*sound:([0-9]+)", data)
            .and_then(|(_, sound)| js::parse_int(sound))
            .unwrap_or_default();
        let thumbnail = unescaped(regex_captures!(r#"cover_thumbnail_urls:\[\{[^}]*url:"((?:\\.|[^"])*)""#, data));
        Ok(Video { author, title, length, thumbnail, url })
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        if url.is_empty() {
            return Err(String::from("Kwai URL not provided"));
        }
        let (_, id) = regex_captures!("/video/([0-9]+)", url).ok_or("Kwai video ID not found")?;
        let video = self.video(app, id).await?;
        let info = json!({
            "identifier": id,
            "title": video.title,
            "author": video.author,
            "length": video.length,
            "sourceName": "kwai",
            "artworkUrl": video.thumbnail,
            "uri": url,
            "isStream": false,
            "isSeekable": true,
            "position": 0,
            "isrc": null,
            "details": []
        });
        Ok(json!({"loadType": "track", "data": track_of(info, json!({}))?}))
    }
}

impl Source for Kwai {
    fn traits(&self) -> Traits {
        Traits { patterns: vec![Regex::clone(&VIDEO)], priority: 60, ..Traits::default() }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async {
            log!("info", "Sources", "Loaded Kwai source.");
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, _app: &'a App, _query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async { Ok(failed("Search not supported for Kwai", "Kwai Source")) }.boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move { self.load(app, url).await.or_else(|reason| Ok(failed(&reason, "Kwai Source"))) }.boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let call = Call::get(request.url).header("User-Agent", AGENT).header("Accept", "*/*").http1();
            Ok(streams::fetch(app, call, |status| (status != 200).then(|| format!("Kwai returned status {status}")))
                .await?
                .typed("mp4"))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move {
            Ok(match self.video(app, &track.identifier).await {
                Ok(video) => {
                    let protocol = if video.url.starts_with("https:") { "https" } else { "http" };
                    json!({"url": video.url, "protocol": protocol, "format": "mp4"})
                }
                Err(reason) => failed(&reason, "StreamLink"),
            })
        }
        .boxed()
    }
}
