use futures_util::FutureExt;
use futures_util::future::join_all;
use lazy_regex::{Lazy, Regex, lazy_regex};
use serde_json::{Value, json};

use super::{Audio, Loaded, Source, Task, Traits, Want, empty, track_of};
use crate::app::App;
use crate::hls::{self, Hls, Playlist};
use crate::js;
use crate::log;
use crate::net::Call;
use crate::streams::{self, AudioStream, StreamRequest};
use crate::track::{self, TrackInfo};

static LINK: Lazy<Regex> =
    lazy_regex!(r"https?://(?:www\.)?(?:bsky\.app|main\.bsky\.dev)/profile/([A-Za-z0-9_.:%-]+)/post/([A-Za-z0-9_]+)");
static AT: Lazy<Regex> = lazy_regex!(r"at://([A-Za-z0-9_.:%-]+)/app\.bsky\.feed\.post/([A-Za-z0-9_]+)");
const STREAM_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/110.0.0.0 Safari/537.36";
const PUBLIC: &str = "https://public.api.bsky.app/xrpc";
const DEFAULT_SERVER: &str = "https://bsky.social";

pub struct Bluesky {
    max_results: Value,
}

struct Embed<'a>(&'a Value);

fn reference(url: &str) -> Option<(String, String)> {
    let found = LINK.captures(url).or_else(|| AT.captures(url))?;
    Some((found.get(1)?.as_str().to_owned(), found.get(2)?.as_str().to_owned()))
}

fn present<'a>(values: impl IntoIterator<Item = &'a Value>) -> &'a Value {
    values.into_iter().find(|value| !value.is_null()).unwrap_or(&Value::Null)
}

impl<'a> Embed<'a> {
    fn of(post: &'a Value) -> Option<Self> {
        let embed = present([js::at(post, "embed.media"), &post["embed"]]);
        js::truthy(embed).then_some(Self(embed))
    }

    fn playlist(&self) -> Option<&'a str> {
        self.0["playlist"].as_str().filter(|playlist| !playlist.is_empty())
    }

    fn cid(&self) -> Option<String> {
        let cid = present([&self.0["cid"], &self.0["video"]["ref"]["$link"]]);
        js::truthy(cid).then(|| js::to_text(cid))
    }
}

fn thread_url(handle: &str, id: &str) -> String {
    format!("{PUBLIC}/app.bsky.feed.getPostThread?uri=at://{handle}/app.bsky.feed.post/{id}&depth=0")
}

async fn duration(app: &App, url: &str) -> f64 {
    let mut url = url.to_owned();
    for _ in 0..8 {
        let Ok(reply) = app.net.request(&Call::get(url.as_str())).await else { break };
        let Some(text) = reply.body.as_str().filter(|_| !reply.failed()) else { break };
        match hls::parse(text, &url) {
            Ok(Playlist::Master { variants, .. }) => match variants.into_iter().next() {
                Some(first) => url = first.url,
                None => break,
            },
            Ok(Playlist::Media(media)) => {
                let seconds = media.segments.iter().map(|segment| segment["duration"].as_f64().unwrap_or(f64::NAN));
                return js::round(seconds.sum::<f64>() * 1000.0);
            }
            Err(_) => break,
        }
    }
    0.0
}

async fn build(app: &App, post: &Value) -> Result<Option<Value>, String> {
    let Some(embed) = Embed::of(post) else { return Ok(None) };
    let playlist = embed.playlist();
    if playlist.is_none() && embed.cid().is_none() {
        return Ok(None);
    }
    let handle = js::at(post, "author.handle").as_str().filter(|handle| !handle.is_empty());
    let id = post["uri"].as_str().and_then(|uri| uri.split('/').next_back()).filter(|id| !id.is_empty());
    let (Some(handle), Some(id)) = (handle, id) else { return Ok(None) };
    let text = present([js::at(post, "record.text"), js::at(post, "value.text")]);
    let text = text.as_str().unwrap_or("Bluesky Media");
    let line: Vec<u16> = text.split('\n').next().unwrap_or_default().encode_utf16().take(72).collect();
    let title = Some(String::from_utf16_lossy(&line)).filter(|title| !title.is_empty());
    let name = js::at(post, "author.displayName").as_str().filter(|name| !name.is_empty());
    let length = match playlist {
        Some(playlist) => duration(app, playlist).await,
        None => 0.0,
    };
    let info = json!({
        "identifier": id,
        "isSeekable": true,
        "author": name.unwrap_or(handle),
        "length": track::number(length),
        "isStream": false,
        "position": 0,
        "title": title.unwrap_or_else(|| String::from("Bluesky Media")),
        "uri": format!("https://bsky.app/profile/{handle}/post/{id}"),
        "artworkUrl": present([&embed.0["thumbnail"], js::at(post, "author.avatar")]),
        "isrc": null,
        "sourceName": "bluesky",
        "details": []
    });
    track_of(info, json!({})).map(Some)
}

fn failed(message: &str, severity: &str) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": severity}})
}

async fn post_of(app: &App, handle: &str, id: &str) -> Result<Option<Value>, String> {
    let reply = app.net.request(&Call::get(thread_url(handle, id))).await?;
    let post = js::at(&reply.body, "thread.post");
    Ok((reply.error.is_none() && js::truthy(post)).then(|| post.clone()))
}

async fn server_of(app: &App, did: &str) -> Result<String, String> {
    let url = match did.strip_prefix("did:web:") {
        Some(host) => format!("https://{host}/.well-known/did.json"),
        None => format!("https://plc.directory/{did}"),
    };
    let reply = app.net.request(&Call::get(url)).await?;
    let services = reply.body["service"].as_array().filter(|_| reply.error.is_none());
    let server = services.into_iter().flatten().find(|entry| entry["type"] == "AtprotoPersonalDataServer");
    let endpoint = server.and_then(|server| server["serviceEndpoint"].as_str()).filter(|url| !url.is_empty());
    Ok(endpoint.unwrap_or(DEFAULT_SERVER).to_owned())
}

impl Bluesky {
    pub fn new(config: &Value) -> Self {
        Self { max_results: config["maxSearchResults"].clone() }
    }

    async fn find(&self, app: &App, query: &str) -> Loaded {
        log!("debug", "Bluesky", "Searching for: {query}");
        let configured = present([&self.max_results, app.setting("search.maxResults")]);
        let limit = if configured.is_null() { String::from("10") } else { js::to_text(configured) };
        let url = format!("{PUBLIC}/app.bsky.feed.searchPosts?q={}&limit={limit}", js::encode_uri_component(query));
        let reply = app.net.request(&Call::get(url)).await?;
        let posts = reply.body["posts"].as_array().filter(|_| reply.error.is_none());
        let built = join_all(posts.into_iter().flatten().map(|post| build(app, post))).await;
        let tracks: Vec<Value> = built.into_iter().filter_map(Result::transpose).collect::<Result<_, _>>()?;
        Ok(if tracks.is_empty() { empty() } else { json!({"loadType": "search", "data": tracks}) })
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        let Some((handle, id)) = reference(url) else { return Ok(empty()) };
        log!("debug", "Bluesky", "Resolving post: {id} by {handle}");
        let Some(post) = post_of(app, &handle, &id).await? else { return Ok(empty()) };
        Ok(match build(app, &post).await? {
            Some(track) => json!({"loadType": "track", "data": track}),
            None => empty(),
        })
    }

    async fn stream(&self, app: &App, track: &TrackInfo) -> Loaded {
        let Some((handle, id)) = reference(track.uri.as_deref().unwrap_or_default()) else {
            return Ok(failed("Invalid Bluesky track URI", "common"));
        };
        let Some(post) = post_of(app, &handle, &id).await? else {
            return Ok(failed("Failed to fetch Bluesky post for streaming", "fault"));
        };
        let Some(embed) = Embed::of(&post) else {
            return Ok(failed("No media found in Bluesky post", "common"));
        };
        if let Some(playlist) = embed.playlist() {
            return Ok(json!({"url": playlist, "protocol": "hls", "format": "mpegts"}));
        }
        let did = js::at(&post, "author.did").as_str().filter(|did| !did.is_empty());
        if let (Some(cid), Some(did)) = (embed.cid(), did) {
            let server = server_of(app, did).await?;
            let url = format!("{server}/xrpc/com.atproto.sync.getBlob?did={did}&cid={cid}");
            return Ok(json!({"url": url, "protocol": "https", "format": "mp4"}));
        }
        Ok(failed("This Bluesky post does not contain a direct video or audio stream.", "common"))
    }
}

impl Source for Bluesky {
    fn traits(&self) -> Traits {
        Traits {
            search_terms: &["bksearch"],
            patterns: vec![Regex::clone(&LINK), Regex::clone(&AT)],
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async { true }.boxed()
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
                let call = Call::get(request.url).header("User-Agent", STREAM_AGENT).http1();
                let refusal =
                    |status| (status != 200).then(|| format!("Failed to load Bluesky stream: status {status}"));
                return Ok(streams::fetch(app, call, refusal).await?.typed("mp4"));
            }
            let hls = Hls {
                url: request.url.to_owned(),
                headers: vec![(String::from("User-Agent"), String::from(STREAM_AGENT))],
                proxy: None,
                segmented: false,
                start: request.start,
                rewrite: None,
            };
            Ok(AudioStream::new(hls::open(app, hls), Some(String::from("mpegts"))))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move { self.stream(app, track).await }.boxed()
    }
}
