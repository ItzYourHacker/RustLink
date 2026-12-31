use futures_util::FutureExt;
use lazy_regex::regex_captures;
use serde_json::{Value, json};

use super::{Audio, Loaded, Source, Task, Traits, Want, track_of};
use crate::app::{App, VERSION};
use crate::audio::input::Output;
use crate::icy::Icy;
use crate::js;
use crate::log;
use crate::net::Call;
use crate::resuming::Resuming;
use crate::streams::{self, AudioStream, StreamRequest};
use crate::track::TrackInfo;

pub struct Http {
    agent: String,
}

struct Answer {
    status: u16,
    headers: http::HeaderMap,
}

fn header(headers: &http::HeaderMap, name: &str) -> String {
    headers.get(name).map(|value| value.as_bytes().iter().map(|&byte| char::from(byte)).collect()).unwrap_or_default()
}

fn kind_of(headers: &http::HeaderMap, url: &str) -> String {
    let kind = header(headers, "content-type");
    let guessed =
        if matches!(kind.as_str(), "" | "application/octet-stream") { streams::extension(url) } else { String::new() };
    if guessed.is_empty() { kind } else { guessed }
}

async fn radio(mut response: reqwest::Response, interval: usize, output: Output) -> Result<(), String> {
    let mut icy = Icy::new(interval);
    loop {
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => return Ok(()),
            Err(reason) => {
                log!("debug", "HTTP Source", "radio went silent: {reason}");
                output.closed().await;
                return Ok(());
            }
        };
        let mut audio = Vec::new();
        icy.push(chunk, &mut audio);
        for chunk in audio {
            if !output.give(chunk).await {
                return Ok(());
            }
        }
    }
}

pub async fn open(app: &App, url: &str, agent: &str) -> Audio {
    let call = Call::get(url).header("Icy-MetaData", "1").header("User-Agent", agent).http1();
    let response = app.net.stream(&call).await?;
    let kind = kind_of(response.headers(), url);
    let interval =
        js::parse_int(&header(response.headers(), "icy-metaint")).and_then(|size| usize::try_from(size).ok());
    if let Some(interval) = interval.filter(|size| *size > 0) {
        return Ok(AudioStream::new(streams::produce(|output| radio(response, interval, output)), Some(kind)));
    }
    let resuming = Resuming::new(app, call.to(response.url().as_str())).without_id3(&kind, url);
    Ok(AudioStream::new(resuming.start(response), Some(kind)))
}

fn is_media(kind: &str) -> bool {
    kind.starts_with("audio/") || kind.starts_with("video/") || kind == "application/octet-stream" || kind.is_empty()
}

fn refusal(message: String) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": "common"}})
}

fn build(url: &str, headers: &http::HeaderMap) -> Loaded {
    let icy = |name: &str| header(headers, name);
    let disposition = icy("content-disposition");
    let file = regex_captures!(r#"filename="([^"]+)""#i, &disposition).map(|(_, name)| name.to_owned());
    let title = Some(icy("icy-name")).filter(|name| !name.is_empty()).or(file);
    let title = title.unwrap_or_else(|| String::from("Unknown"));
    let description = icy("icy-description");
    let station = Some(icy("icy-url")).filter(|value| !value.is_empty()).unwrap_or_else(|| url.to_owned());
    let rate = icy("icy-br");
    let audio = icy("ice-audio-info");
    let first = audio.split(';').next().and_then(|part| part.split('=').nth(1)).unwrap_or_default();
    let number = [rate.as_str(), first].into_iter().find(|text| !text.is_empty()).unwrap_or("0");
    let bitrate = js::parse_int(number);
    let artwork =
        (url.starts_with("https://cdn.discordapp.com") && icy("content-type").contains("video/")).then(|| {
            let cleaned = url.strip_suffix('&').unwrap_or(url);
            let base = cleaned.replacen("https://cdn.discordapp.com", "https://media.discordapp.net", 1);
            let separator = if base.contains('?') { '&' } else { '?' };
            format!("{base}{separator}format=webp")
        });
    let live = !icy("icy-metaint").is_empty() || !headers.contains_key("content-length");
    let author = Some(description).filter(|value| !value.is_empty()).unwrap_or_else(|| String::from("unknown"));
    let info = json!({
        "identifier": url,
        "isSeekable": !live,
        "author": author,
        "length": -1,
        "isStream": live,
        "position": 0,
        "title": title,
        "uri": url,
        "artworkUrl": null,
        "isrc": null,
        "sourceName": "http"
    });
    let plugin = json!({
        "bitrate": bitrate,
        "genre": icy("icy-genre"),
        "stationUrl": station,
        "artworkUrl": artwork,
        "icyBr": rate,
        "audioInfo": audio
    });
    Ok(json!({"loadType": "track", "data": track_of(info, plugin)?}))
}

impl Http {
    pub fn new(config: &Value) -> Self {
        let configured = js::at(config, "userAgent").as_str().filter(|agent| !agent.is_empty());
        let agent = configured.map_or_else(|| format!("rustlink/{VERSION}"), str::to_owned);
        Self { agent }
    }

    async fn probe(&self, app: &App, url: &str) -> Result<Answer, String> {
        let head = Call::new(http::Method::HEAD, url).header("User-Agent", &self.agent).http1();
        match app.net.request(&head).await {
            Ok(reply)
                if reply.error.is_none() && reply.status < 400 && is_media(&header(&reply.headers, "content-type")) =>
            {
                return Ok(Answer { status: reply.status, headers: reply.headers });
            }
            Ok(_) => {}
            Err(reason) => log!(
                "warn",
                "HTTP Source",
                "HEAD request failed for URL: {url} with error: {reason} - falling back to GET request (this is expected for some servers that do not support HEAD)"
            ),
        }
        let get = Call::get(url).header("User-Agent", &self.agent).http1();
        let response = app.net.stream(&get).await?;
        Ok(Answer { status: response.status().as_u16(), headers: response.headers().clone() })
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        let answer = match self.probe(app, url).await {
            Ok(answer) => answer,
            Err(reason) => return Ok(refusal(format!("Failed to resolve URL: {reason}"))),
        };
        if answer.status >= 400 {
            return Ok(refusal(format!("HTTP error {} while resolving", answer.status)));
        }
        let kind = header(&answer.headers, "content-type");
        if !is_media(&kind) {
            return Ok(refusal(format!("Unsupported content type: {kind}")));
        }
        build(url, &answer.headers).or_else(|reason| Ok(refusal(format!("Failed to resolve URL: {reason}"))))
    }
}

impl Source for Http {
    fn traits(&self) -> Traits {
        Traits { priority: 10, ..Traits::default() }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async { true }.boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        self.load(app, query).boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        self.load(app, url).boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let opened = open(app, request.url, &self.agent).await;
            opened.inspect_err(|reason| log!("error", "Sources", "Failed to load http stream: {reason}"))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, _app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move { Ok(json!({"url": track.uri, "protocol": "http"})) }.boxed()
    }
}
