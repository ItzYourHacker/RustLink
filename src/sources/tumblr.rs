use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures};
use serde_json::{Value, json};

use super::{Audio, Loaded, Source, Task, Traits, Want, empty, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::Call;
use crate::streams::{self, StreamRequest};
use crate::track::{self, TrackInfo};

static BLOG: Lazy<Regex> = lazy_regex!(r"https?://([^/?#&]+)\.tumblr\.com/(?:post|video|([a-zA-Z0-9-]+))/([0-9]+)"i);
static SITE: Lazy<Regex> = lazy_regex!(r"https?://(?:www\.)?tumblr\.com/([^/]+)/([0-9]+)"i);

pub struct Tumblr;

fn post_of(url: &str) -> Option<(String, String)> {
    let text = |found: Option<lazy_regex::regex::Match>| found.map(|found| found.as_str().to_owned());
    if let Some(found) = BLOG.captures(url) {
        let blog = text(found.get(2)).or_else(|| text(found.get(1)))?;
        return Some((blog, text(found.get(3))?));
    }
    let found = SITE.captures(url)?;
    Some((text(found.get(1))?, text(found.get(2))?))
}

fn first<'a>(values: impl IntoIterator<Item = &'a Value>) -> Option<&'a Value> {
    values.into_iter().find(|value| js::truthy(value))
}

fn info(identifier: &str, author: &str, length: f64, title: &str, uri: &str, artwork: Value) -> Value {
    json!({
        "identifier": identifier,
        "isSeekable": true,
        "author": author,
        "length": track::number(length),
        "isStream": false,
        "position": 0,
        "title": title,
        "uri": uri,
        "artworkUrl": artwork,
        "isrc": null,
        "sourceName": "tumblr"
    })
}

fn native(html: &str, blog: &str, url: &str) -> Result<Option<Value>, String> {
    let Some((_, state)) = regex_captures!(r#"id="___INITIAL_STATE___">\s*(\{.*?\})\s*</script>"#, html) else {
        return Ok(None);
    };
    let state: Value = match serde_json::from_str(state) {
        Ok(state) => state,
        Err(reason) => {
            log!("debug", "Tumblr", "Failed to parse initial state: {reason}");
            return Ok(None);
        }
    };
    let posts = js::at(&state, "PeeprRoute.initialTimeline.objects").as_array();
    let Some(post) = posts.into_iter().flatten().find(|post| post["objectType"] == "post") else { return Ok(None) };
    let content = |kind: &str| post["content"].as_array()?.iter().find(|entry| entry["type"] == kind);
    let Some(media) = content("video").or_else(|| content("audio")) else { return Ok(None) };
    let Some(direct) = first([&media["url"], js::at(media, "media.url")]) else { return Ok(None) };
    let text = |values: [&Value; 2], otherwise: &str| first(values).map_or_else(|| otherwise.to_owned(), js::to_text);
    let artwork = first([js::at(post, "poster.0.url"), &post["thumbnail"]]).cloned().unwrap_or_default();
    let details = info(
        &text([&post["idString"], &post["id"]], url),
        &text([&post["blogName"], &Value::Null], blog),
        first([&post["duration"]]).and_then(Value::as_f64).unwrap_or_default() * 1000.0,
        &text([&post["summary"], &Value::Null], "Tumblr Content"),
        &text([&post["postUrl"], &Value::Null], url),
        artwork,
    );
    track_of(details, json!({"directUrl": direct})).map(Some)
}

const STREAM_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
impl Tumblr {
    async fn load(&self, app: &App, url: &str) -> Loaded {
        let Some((blog, id)) = post_of(url) else { return Ok(empty()) };
        let reply = app.net.request(&Call::get(url).header("User-Agent", "WhatsApp/2.0").http1()).await?;
        let html = if js::truthy(&reply.body) { js::to_text(&reply.body) } else { String::new() };
        if reply.status != 200 || html.is_empty() {
            return Ok(empty());
        }
        if let Some(track) = native(&html, &blog, url)? {
            return Ok(json!({"loadType": "track", "data": track}));
        }
        let youtube = regex_captures!(r#"https?://(?:www\.)?youtube\.com/embed/([^"?]+)"#, &html)
            .or_else(|| regex_captures!(r#"https?://www\.youtube\.com/watch\?v=([^"&?]+)"#, &html));
        if let Some((_, video)) = youtube {
            return app.sources.resolve(app, &format!("https://www.youtube.com/watch?v={video}")).await;
        }
        if let Some((_, video)) = regex_captures!(r"https?://player\.vimeo\.com/video/([0-9]+)", &html) {
            return app.sources.resolve(app, &format!("https://vimeo.com/{video}")).await;
        }
        let title = regex_captures!(r#"<title data-rh="true">(.*?)</title>"#i, &html)
            .or_else(|| regex_captures!("<title>(.*?)</title>"i, &html))
            .map(|(_, title)| title)
            .filter(|title| !title.is_empty());
        let title = title.map_or_else(
            || String::from("Tumblr Content"),
            |title| js::trim(&title.replacen(" – @", " by @", 1).replacen(" on Tumblr", "", 1)).to_owned(),
        );
        let video = regex_captures!(r#"<meta data-rh="" content="(.*?)" property="og:video""#i, &html)
            .map(|(_, video)| video)
            .filter(|video| !video.is_empty())
            .or_else(|| regex_captures!(r#"<meta property="og:video" content="(.*?)""#i, &html).map(|(_, v)| v));
        let Some(video) = video.filter(|video| !video.is_empty()) else {
            log!("debug", "Tumblr", "No native media or supported embed found in {url}");
            return Ok(empty());
        };
        let artwork = regex_captures!(r#"<meta property="og:image" content="(.*?)""#i, &html)
            .map(|(_, image)| image)
            .filter(|image| !image.is_empty());
        let details = info(&id, &blog, 0.0, &title, url, artwork.into());
        Ok(json!({"loadType": "track", "data": track_of(details, json!({"directUrl": video}))?}))
    }

    async fn loaded(&self, app: &App, url: &str) -> Loaded {
        self.load(app, url).await.or_else(|reason| {
            log!("error", "Tumblr", "Resolution failed: {reason}");
            Ok(json!({"loadType": "error", "exception": {"message": reason, "severity": "fault"}}))
        })
    }
}

impl Source for Tumblr {
    fn traits(&self) -> Traits {
        Traits { patterns: vec![Regex::clone(&BLOG), Regex::clone(&SITE)], priority: 60, ..Traits::default() }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async {
            log!("info", "Sources", "Loaded Tumblr source.");
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, _app: &'a App, _query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async { Err(String::from("Source tumblr not found or does not support search")) }.boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move { self.loaded(app, url).await }.boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let call = Call::get(request.url)
                .header("User-Agent", STREAM_AGENT)
                .header("Referer", "https://www.tumblr.com/")
                .http1();
            let kind = if request.url.contains(".mp3") { "audio/mpeg" } else { "video/mp4" };
            Ok(streams::fetch(app, call, streams::any).await?.typed(kind))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move {
            let result = self.loaded(app, track.uri.as_deref().unwrap_or_default()).await?;
            if result["loadType"] != "track" || result["data"].get("pluginInfo").is_none() {
                return Err(String::from("Failed to extract Tumblr media URL"));
            }
            let Some(url) = js::at(&result, "data.pluginInfo.directUrl").as_str() else {
                return Err(String::from("Cannot read properties of undefined (reading 'includes')"));
            };
            let format = if url.contains(".mp3") { "mp3" } else { "mp4" };
            Ok(json!({"url": url, "protocol": "https", "format": format}))
        }
        .boxed()
    }
}
