use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures, regex_replace_all};
use serde_json::{Value, json};

use super::{Audio, Loaded, Source, Task, Traits, Want, empty, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::Call;
use crate::streams::{self, StreamRequest};
use crate::track::{self, TrackInfo};

static AUDIO: Lazy<Regex> = lazy_regex!(r"^https?://(?:www\.)?newgrounds\.com/audio/listen/([0-9]+)(?:[/?#]|$)"i);
const BASE: &str = "https://www.newgrounds.com";
const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/151.0.0.0 Safari/537.36";

pub struct Newgrounds;

struct Page {
    identifier: String,
    stream: String,
    version: f64,
    duration: f64,
    title: String,
    author: String,
}

fn listen_url(identifier: &str) -> String {
    format!("{BASE}/audio/listen/{identifier}")
}

fn thousands(identifier: &str) -> f64 {
    (js::parse_number(identifier) / 1000.0).floor()
}

fn slug(title: &str) -> String {
    let kept = regex_replace_all!(r"[^\p{L}\p{N}\s-]", title, "");
    regex_replace_all!(r"\s+", &kept, "-").into_owned()
}

fn field(player: &str, name: &str, value: &str) -> Option<String> {
    let pattern = Regex::new(&format!(r#"['"]{name}['"]\s*:\s*({value})"#)).ok()?;
    Some(pattern.captures(player)?.get(1)?.as_str().to_owned())
}

fn string_field(player: &str, name: &str) -> Option<String> {
    let literal = field(player, name, r#""(?:\\.|[^"\\])*""#)?;
    serde_json::from_str::<String>(&literal).ok().filter(|value| !value.is_empty())
}

fn number_field(player: &str, name: &str) -> Option<f64> {
    field(player, name, r"-?[0-9]+(?:\.[0-9]+)?").map(|text| js::parse_number(&text)).filter(|n| n.is_finite())
}

fn read_player(html: &str) -> Result<Option<Page>, String> {
    let found = regex_captures!(r"NgAudioPlayer\.fromListenPage\(\s*\{([\s\S]*?)\}\s*,\s*[0-9]+\s*\)", html);
    let Some((_, player)) = found.filter(|(_, player)| !player.is_empty()) else { return Ok(None) };
    let incomplete = || String::from("Newgrounds player metadata is incomplete");
    let identifier = number_field(player, "generic_id").ok_or_else(incomplete)?;
    let stream = string_field(player, "url").ok_or_else(incomplete)?;
    Ok(Some(Page {
        identifier: js::number_to_string(identifier),
        stream: if stream.starts_with("//") { format!("https:{stream}") } else { stream },
        version: number_field(player, "version").ok_or_else(incomplete)?,
        duration: number_field(player, "duration").ok_or_else(incomplete)?,
        title: string_field(player, "title").ok_or_else(incomplete)?,
        author: string_field(player, "author").ok_or_else(incomplete)?,
    }))
}

impl Newgrounds {
    async fn preview(&self, app: &App, url: &str) -> Result<Option<Page>, String> {
        let Some(identifier) = AUDIO.captures(url).and_then(|found| found.get(1)) else { return Ok(None) };
        let identifier = identifier.as_str().to_owned();
        let target = format!("https://cardyb.bsky.app/v1/extract?url={}", js::encode_uri_component(url));
        let reply = app.net.request(&Call::get(target).header("User-Agent", AGENT)).await?;
        let title = js::at(&reply.body, "title").as_str().map(js::trim).filter(|title| !title.is_empty());
        let Some(title) = title.filter(|_| reply.status == 200 && !js::truthy(js::at(&reply.body, "error"))) else {
            return Ok(None);
        };
        let directory = js::number_to_string(thousands(&identifier) * 1000.0);
        let image = js::at(&reply.body, "image").as_str().unwrap_or_default();
        let version = regex_captures!("f([0-9]+)", image).map_or(0.0, |(_, number)| js::parse_number(number));
        Ok(Some(Page {
            stream: format!("https://audio-download.ngfiles.com/{directory}/{identifier}_{}.mp3", slug(title)),
            version,
            duration: 0.0,
            title: title.to_owned(),
            author: String::from("Unknown Artist"),
            identifier,
        }))
    }

    async fn page(&self, app: &App, url: &str) -> Result<Option<Page>, String> {
        let call = Call::get(url).header("Accept", "text/html,application/xhtml+xml").header("User-Agent", AGENT);
        let reply = app.net.request(&call).await?;
        if reply.status == 403 {
            return self.preview(app, url).await;
        }
        if reply.status == 404 {
            return Ok(None);
        }
        if let Some(reason) = reply.error {
            return Err(reason);
        }
        if reply.status != 200 {
            return Err(format!("Newgrounds returned page status {}", reply.status));
        }
        let html = reply.body.as_str().filter(|html| !html.is_empty());
        read_player(html.ok_or("Newgrounds returned an unreadable page")?)
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        let Some(audio) = self.page(app, url).await? else { return Ok(empty()) };
        let directory = js::number_to_string(thousands(&audio.identifier));
        let artwork = format!(
            "https://aicon.ngfiles.com/{directory}/{}_medium.png?f{}",
            audio.identifier,
            js::number_to_string(audio.version)
        );
        let info = json!({
            "identifier": audio.identifier,
            "isSeekable": true,
            "author": audio.author,
            "length": track::number(js::round(audio.duration * 1000.0)),
            "isStream": false,
            "position": 0,
            "title": audio.title,
            "uri": listen_url(&audio.identifier),
            "artworkUrl": artwork,
            "isrc": null,
            "sourceName": "newgrounds"
        });
        Ok(json!({"loadType": "track", "data": track_of(info, json!({}))?}))
    }

    async fn stream(&self, app: &App, track: &TrackInfo) -> Loaded {
        let id = &track.identifier;
        if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(String::from("Invalid Newgrounds audio identifier"));
        }
        let url = match self.page(app, &listen_url(id)).await? {
            Some(audio) => audio.stream,
            None => {
                let directory = js::number_to_string(thousands(id) * 1000.0);
                let title = slug(js::trim(&track.title));
                if title.is_empty() {
                    return Err(String::from("Newgrounds audio is unavailable"));
                }
                let artwork = track.artwork_url.as_deref().unwrap_or_default();
                let version = regex_captures!("[?&]f([0-9]+)", artwork).map(|(_, v)| format!("?f{v}"));
                let version = version.unwrap_or_default();
                format!("https://audio-download.ngfiles.com/{directory}/{id}_{title}.mp3{version}")
            }
        };
        Ok(json!({"url": url, "protocol": "https", "format": "mp3"}))
    }
}

fn problem(message: &str, cause: &str) -> Value {
    json!({"message": message, "severity": "fault", "cause": cause})
}

impl Source for Newgrounds {
    fn traits(&self) -> Traits {
        Traits { patterns: vec![Regex::clone(&AUDIO)], priority: 50, ..Traits::default() }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async {
            log!("info", "Sources", "Loaded Newgrounds source.");
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, _app: &'a App, _query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async { Err(String::from("Source newgrounds not found or does not support search")) }.boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            if !AUDIO.is_match(url) {
                return Ok(empty());
            }
            self.load(app, url).await.or_else(|reason| {
                log!("error", "Newgrounds", "Failed to resolve audio: {reason}");
                let exception = problem(&reason, "Newgrounds page extraction failed");
                Ok(json!({"loadType": "error", "exception": exception}))
            })
        }
        .boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let call = Call::get(request.url)
                .header("Accept", "audio/mpeg,audio/*;q=0.9,*/*;q=0.8")
                .header("Referer", request.track.uri.as_deref().unwrap_or_default())
                .header("User-Agent", AGENT);
            let refusal =
                |status| (!(200..300).contains(&status)).then(|| format!("Newgrounds returned stream status {status}"));
            Ok(streams::fetch(app, call, refusal).await?.typed("audio/mpeg"))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move {
            self.stream(app, track)
                .await
                .or_else(|reason| Ok(json!({"exception": problem(&reason, "Newgrounds stream extraction failed")})))
        }
        .boxed()
    }
}
