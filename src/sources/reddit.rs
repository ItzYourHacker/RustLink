use futures_util::FutureExt;
use http::Method;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc2822;
use url::Url;

use super::{Audio, Loaded, Source, Task, Traits, Want, track_of};
use crate::app::App;
use crate::js;
use crate::net::Call;
use crate::streams::{self, StreamRequest};
use crate::track::{self, TrackInfo};

static COMMENTS: Lazy<Regex> = lazy_regex!(r"^https?://(?:www\.)?reddit\.com/r/[^/]+/comments/[^/]+");
static VIDEO: Lazy<Regex> = lazy_regex!(r"^https?://(?:www\.)?reddit\.com/video/[^/]+");
static SHARE: Lazy<Regex> = lazy_regex!(r"^https?://(?:www\.)?reddit\.com/r/[^/]+/s/[^/]+");
const BASE: &str = "https://www.reddit.com";
const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/150.0.0.0 Safari/537.36";
const LOID: &str = "reddit_loid";
const LOID_MS: i64 = 24 * 60 * 60 * 1000;

pub struct Reddit;

struct Media {
    id: String,
    video: String,
    audio: Option<String>,
    sub: Option<String>,
    title: String,
    author: String,
    thumbnail: Option<String>,
    duration: f64,
}

enum Found {
    Media(Box<Media>),
    Refused(&'static str),
}

#[derive(Default)]
struct Link {
    id: Option<String>,
    short: Option<String>,
    share: Option<String>,
    sub: Option<String>,
}

fn link_of(url: &str) -> Link {
    if let Some((_, short)) = regex_captures!("/video/([^/?]+)", url) {
        return Link { short: Some(short.to_owned()), ..Link::default() };
    }
    if let Some((_, id)) = regex_captures!("/comments/([^/?]+)", url) {
        return Link { id: Some(id.to_owned()), ..Link::default() };
    }
    match regex_captures!("/r/([^/]+)/s/([^/?]+)", url) {
        Some((_, sub, share)) => Link { sub: Some(sub.to_owned()), share: Some(share.to_owned()), ..Link::default() },
        None => Link::default(),
    }
}

fn browsing(method: Method, url: &str) -> Call {
    Call::new(method, url).header("user-agent", AGENT).header("accept", "application/json")
}

async fn redirected(app: &App, url: &str) -> Result<Option<String>, String> {
    let reply = app.net.request(&browsing(Method::HEAD, url)).await?;
    let Some(location) = reply.header("location") else { return Ok(None) };
    let target = Url::parse(url).and_then(|base| base.join(location)).map_err(|_| String::from("Invalid URL"))?;
    Ok(regex_captures!("/comments/([^/?]+)", target.as_str()).map(|(_, id)| id.to_owned()))
}

fn lifetime(cookie: &str) -> i64 {
    if let Some((_, seconds)) = regex_captures!(r";\s*max-age=([0-9]+)"i, cookie) {
        return js::parse_int(seconds).map_or(LOID_MS, |seconds| seconds.saturating_mul(1000));
    }
    let expires = regex_captures!(r";\s*expires=([^;]+)"i, cookie)
        .and_then(|(_, date)| OffsetDateTime::parse(date, &Rfc2822).ok())
        .map(|date| (date.unix_timestamp_nanos() / 1_000_000) as i64 - js::now_ms());
    expires.filter(|left| *left > 0).unwrap_or(LOID_MS)
}

async fn loid(app: &App) -> Option<String> {
    if let Some(held) = app.credentials.get(LOID).as_ref().and_then(Value::as_str).filter(|held| !held.is_empty()) {
        return Some(held.to_owned());
    }
    let front = format!("{BASE}/");
    let reply = app.net.request(&Call::get(front.as_str()).header("User-Agent", AGENT)).await.ok()?;
    if reply.error.is_some() {
        return None;
    }
    let (_, token) = regex_captures!(r#"name="token"\s+value="([^"]+)""#, reply.text())?;
    let (_, secret) = regex_captures!(r#"await\([^)]*\)\("([0-9a-f]+)"\)"#, reply.text())?;
    let mut url = Url::parse(&front).ok()?;
    url.query_pairs_mut()
        .append_pair("solution", &format!("{secret}{secret}"))
        .append_pair("js_challenge", "1")
        .append_pair("token", token)
        .append_pair("jsc_orig_r", "");
    let call = Call::get(url.as_str()).header("User-Agent", AGENT).header("Referer", front.as_str());
    let reply = app.net.request(&call).await.ok()?;
    let cookies: Vec<&str> =
        reply.headers.get_all("set-cookie").iter().filter_map(|value| value.to_str().ok()).collect();
    let cookie = cookies.join(",");
    let (_, found) = regex_captures!(r"(?:^|,\s*)loid=([^;]+)", &cookie)?;
    app.credentials.set(LOID, found.into(), lifetime(&cookie));
    Some(found.to_owned())
}

async fn audio_of(app: &App, video: &str) -> Result<Option<String>, String> {
    let base = video.split('_').next().unwrap_or(video);
    let dash = video.split("DASH").next().unwrap_or(video);
    let first = if video.contains(".mp4") { format!("{base}_audio.mp4") } else { format!("{dash}audio") };
    let variants =
        [first, format!("{base}_AUDIO_128.mp4"), format!("{base}_audio.mp3"), format!("{base}_AUDIO_128.mp3")];
    for audio in variants {
        let reply = app.net.request(&Call::new(Method::HEAD, audio.as_str())).await?;
        if reply.status == 200 {
            return Ok(Some(audio));
        }
    }
    Ok(None)
}

async fn media(app: &App, mut link: Link) -> Result<Found, String> {
    if let Some(short) = &link.short
        && let Some(id) = redirected(app, &format!("{BASE}/video/{short}")).await?
    {
        link = Link { id: Some(id), ..Link::default() };
    }
    if link.id.is_none()
        && let (Some(share), Some(sub)) = (&link.share, &link.sub)
    {
        link.id = redirected(app, &format!("{BASE}/r/{sub}/s/{share}")).await?;
    }
    let Some(id) = link.id else { return Ok(Found::Refused("fetch.short_link")) };
    let loid = loid(app).await;
    let mut call = browsing(Method::GET, &format!("{BASE}/comments/{id}.json"));
    if let Some(loid) = loid {
        call = call.header("Cookie", format!("loid={loid}"));
    }
    let reply = app.net.request(&call).await?;
    let Some(listings) = reply.body.as_array().filter(|_| !reply.failed()) else {
        return Ok(Found::Refused("fetch.fail"));
    };
    let first = listings.first().filter(|listing| !listing.is_null());
    let first = first.ok_or("Cannot read properties of undefined (reading 'data')")?;
    let post = js::at(first, "data.children.0.data");
    if !js::truthy(post) {
        return Ok(Found::Refused("fetch.fail"));
    }
    if post["url"].as_str().is_some_and(|url| url.ends_with(".gif")) {
        return Ok(Found::Refused("gifs are not supported"));
    }
    let hosted = js::at(post, "secure_media.reddit_video");
    let video = hosted["fallback_url"].as_str().and_then(|url| url.split('?').next()).filter(|url| !url.is_empty());
    let Some(video) = video else { return Ok(Found::Refused("fetch.empty")) };
    let audio = audio_of(app, video).await?;
    let author = post["author"].as_str().filter(|author| !author.is_empty());
    let thumbnail = [js::at(post, "preview.images.0.source.url"), &post["thumbnail"]]
        .into_iter()
        .find_map(|value| value.as_str().filter(|url| !url.is_empty()))
        .map(|url| url.replace("&amp;", "&"));
    let title = Some(&post["title"]).filter(|title| js::truthy(title)).map(js::to_text);
    Ok(Found::Media(Box::new(Media {
        id,
        video: video.to_owned(),
        audio,
        sub: link.sub,
        title: title.unwrap_or_else(|| String::from("Reddit Video")),
        author: author.map_or_else(|| String::from("Reddit"), |author| format!("u/{author}")),
        thumbnail,
        duration: hosted["duration"].as_f64().unwrap_or_default() * 1000.0,
    })))
}

fn failed(message: &str, severity: &str) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": severity}})
}

fn plugin(media: &Media) -> Value {
    let mut plugin = Map::new();
    let Some(audio) = &media.audio else {
        plugin.insert(String::from("typeId"), "redirect".into());
        plugin.insert(String::from("urls"), media.video.clone().into());
        return plugin.into();
    };
    let source = match &media.sub {
        Some(sub) => format!("{}_{}", sub.to_lowercase(), media.id),
        None => media.id.clone(),
    };
    plugin.insert(String::from("typeId"), "tunnel".into());
    plugin.insert(String::from("urls"), json!([media.video, audio]));
    plugin.insert(String::from("type"), "merge".into());
    plugin.insert(String::from("audioFilename"), format!("reddit_{source}_audio").into());
    plugin.insert(String::from("filename"), format!("reddit_{source}.mp4").into());
    plugin.into()
}

impl Reddit {
    async fn load(&self, app: &App, url: &str) -> Loaded {
        let media = match media(app, link_of(url)).await? {
            Found::Media(media) => media,
            Found::Refused(reason) => return Ok(failed(reason, "fault")),
        };
        let length = if media.duration == 0.0 { -1.0 } else { media.duration };
        let info = json!({
            "identifier": media.id,
            "isSeekable": true,
            "author": media.author,
            "length": track::number(length),
            "isStream": false,
            "position": 0,
            "title": media.title,
            "uri": url,
            "artworkUrl": media.thumbnail,
            "isrc": null,
            "sourceName": "reddit",
            "details": []
        });
        Ok(json!({"loadType": "track", "data": track_of(info, plugin(&media))?}))
    }
}

impl Source for Reddit {
    fn traits(&self) -> Traits {
        Traits {
            patterns: vec![Regex::clone(&COMMENTS), Regex::clone(&VIDEO), Regex::clone(&SHARE)],
            priority: 65,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async { true }.boxed()
    }

    fn search<'a>(&'a self, _app: &'a App, _query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async { Ok(failed("Search not supported for Reddit", "common")) }.boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move { self.load(app, url).await }.boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let kind = if request.url.ends_with(".mp3") { "mp3" } else { "mp4" };
            Ok(streams::fetch(app, Call::get(request.url), |status| {
                (status != 200).then(|| format!("Reddit returned status {status}"))
            })
            .await?
            .typed(kind))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move {
            let link = link_of(track.uri.as_deref().unwrap_or_default());
            Ok(match media(app, link).await? {
                Found::Refused(reason) => failed(reason, "fault"),
                Found::Media(media) => match &media.audio {
                    Some(audio) => json!({"url": audio, "protocol": "https", "format": "mp3"}),
                    None => json!({"url": media.video, "protocol": "https", "format": "mp4"}),
                },
            })
        }
        .boxed()
    }
}
