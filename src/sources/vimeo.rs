use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, regex_captures, regex_is_match};
use serde_json::{Map, Value, json};
use url::Url;
use url::form_urlencoded::Serializer;

use super::lenient_base64;
use super::{Audio, Loaded, Source, Task, Traits, Want, empty, track_of};
use crate::app::App;
use crate::hls::{self, Hls};
use crate::js;
use crate::log;
use crate::net::{self, Call, Reply};
use crate::streams::{self, AudioStream, StreamRequest};
use crate::track::{self, TrackInfo};
use bytes::Bytes;

static LINKS: Lazy<Vec<Regex>> = Lazy::new(|| {
    [
        r"(?i)^https?://(?:www\.)?vimeo\.com/([0-9]+)(?:|[/?#])",
        r"(?i)^https?://player\.vimeo\.com/video/([0-9]+)(?:|[/?#])",
        r"(?i)^https?://(?:www\.)?vimeo\.com/channels/[^/]+/([0-9]+)(?:|[/?#])",
        r"(?i)^https?://(?:www\.)?vimeo\.com/groups/[^/]+/videos/([0-9]+)(?:|[/?#])",
        r"(?i)^https?://(?:www\.)?vimeo\.com/album/[0-9]+/video/([0-9]+)(?:|[/?#])",
        r"(?i)^https?://(?:www\.)?vimeo\.com/showcase/[0-9]+/video/([0-9]+)(?:|[/?#])",
    ]
    .iter()
    .filter_map(|pattern| Regex::new(pattern).ok())
    .collect()
});
const BASE: &str = "https://vimeo.com";
const API: &str = "https://api.vimeo.com";
const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36";
const CDNS: &[&str] = &["akfire_interconnect_quic", "fastly_skyfire"];
const PLAYER: &str = "autoplay=0&muted=0&badge=1&title=0&portrait=0&byline=0&share=1&like=1&watch_later=1&transparent=0&ask_ai=0&transcript=0&preload=auto&chapters=1&airplay=1&audio_tracks=1&chromecast=1&cc=1&cc_track_menu=1&disable_context_menu=0&colors=000000%2C00adef%2Cffffff%2C000000&fullscreen=1&vimeo_logo=1&pip=1&playbar=1&play_button_position=auto&quality_selector=1&speed=1&skipping_forward=1&volume=1&outro=beginning";

pub struct Vimeo;

struct Video {
    title: Value,
    author: String,
    duration: f64,
    artwork: Value,
}

fn video_id(url: &str) -> Option<&str> {
    LINKS.iter().find_map(|link| link.captures(url)?.get(1).map(|id| id.as_str()))
}

fn call(url: impl Into<String>, headers: &[(&str, &str)]) -> Call {
    let mut call = Call::get(url).header("User-Agent", AGENT);
    for (name, value) in headers {
        call = call.header(name, *value);
    }
    call.max_body = 5 * 1024 * 1024;
    call.http1().timeout(15_000)
}

fn media_call(url: &str) -> Call {
    let origin = format!("{BASE}/");
    let mut call = call(url, &[("Accept", "*/*"), ("Origin", BASE), ("Referer", &origin)]);
    call.max_body = 2 * 1024 * 1024;
    call
}

fn author_of(value: &Value) -> String {
    if js::truthy(value) { js::to_text(value) } else { String::from("Unknown") }
}

fn page_url(id: &str, hash: Option<&str>) -> String {
    let query = hash.map(|hash| format!("?h={hash}")).unwrap_or_default();
    format!("{BASE}/{id}{query}")
}

fn coalesce<'a>(values: impl IntoIterator<Item = &'a Value>) -> &'a Value {
    values.into_iter().find(|value| !value.is_null()).unwrap_or(&Value::Null)
}

fn files_of(config: &Value) -> Option<&Value> {
    let at = |path: &str| js::at(config, path);
    let files = coalesce([at("request.files"), at("video.files"), at("files"), at("clip.files")]);
    if js::truthy(files) {
        return Some(files);
    }
    let nested = coalesce([at("config"), at("player.config"), at("data.config")]);
    if js::truthy(nested) { files_of(nested) } else { None }
}

fn pick_cdn<'a>(cdns: &'a Value, preferred: &Value) -> Option<&'a Value> {
    let cdns = cdns.as_object()?;
    let fallback = preferred.as_str().filter(|name| !name.is_empty()).and_then(|name| cdns.get(name));
    CDNS.iter().find_map(|name| cdns.get(*name)).or(fallback).or_else(|| cdns.values().next())
}

fn number_of(track: &Value, keys: &[&str]) -> f64 {
    coalesce(keys.iter().map(|key| &track[*key])).as_f64().unwrap_or_default()
}

fn best_of<'a>(tracks: impl Iterator<Item = &'a Value>, rank: impl Fn(&Value) -> (f64, f64)) -> Option<&'a Value> {
    tracks.fold(None, |best, track| match best {
        Some(held) if rank(track).partial_cmp(&rank(held)) != Some(std::cmp::Ordering::Greater) => Some(held),
        _ => Some(track),
    })
}

fn slashed(value: &Value) -> String {
    match value.as_str() {
        Some(text) if !text.is_empty() && !text.ends_with('/') => format!("{text}/"),
        text => text.unwrap_or_default().to_owned(),
    }
}

fn put(map: &mut Map<String, Value>, name: &str, value: Option<&Value>) {
    if let Some(value) = value {
        map.insert(name.to_owned(), value.clone());
    }
}

fn segmented(url: &str, playlist: &Value) -> Loaded {
    let listed = |name: &str| playlist[name].as_array().into_iter().flatten();
    let bitrate = |track: &Value| number_of(track, &["avg_bitrate", "bitrate"]);
    let playable = listed("audio").filter(|track| {
        track["segments"].as_array().is_some_and(|segments| !segments.is_empty())
            && js::truthy(&track["init_segment"])
            && regex_is_match!("mp4a|aac"i, &js::to_text(coalesce([&track["codecs"], &Value::from("")])))
    });
    let audio = best_of(playable, |track| (number_of(track, &["sample_rate", "audio_sample_rate"]), bitrate(track)));
    let video = best_of(listed("video"), |track| (bitrate(track), 0.0))
        .filter(|track| track["segments"].as_array().is_some_and(|segments| !segments.is_empty()));
    let chosen = audio.or(video).ok_or("Vimeo playlist has no compatible audio track")?;
    let rate = chosen.get("avg_bitrate").filter(|rate| !rate.is_null()).or_else(|| chosen.get("bitrate"));
    let segments = chosen["segments"].as_array().cloned().unwrap_or_default();
    let count = segments.len();
    let codecs = if audio.is_some() {
        Some(coalesce([&chosen["codecs"], &Value::from("")]).clone())
    } else {
        chosen.get("codecs").cloned()
    };
    let sample_rate = audio.map(|audio| {
        let found = coalesce([&audio["sample_rate"], &audio["audio_sample_rate"]]);
        if found.is_null() { Value::from(48_000) } else { found.clone() }
    });
    let mut data = Map::new();
    data.insert(String::from("playlistUrl"), url.into());
    data.insert(String::from("basePath"), slashed(&playlist["base_url"]).into());
    data.insert(String::from("trackPath"), slashed(&chosen["base_url"]).into());
    data.insert(String::from("initSegment"), chosen["init_segment"].clone());
    data.insert(String::from("segments"), segments.into());
    put(&mut data, "duration", chosen.get("duration"));
    put(&mut data, "bitrate", rate);
    put(&mut data, "codecs", codecs.as_ref());
    put(&mut data, "sampleRate", sample_rate.as_ref());
    put(&mut data, "clipId", playlist.get("clip_id"));
    data.insert(String::from("isDashFormat"), (chosen["format"] == "dash").into());
    data.insert(String::from("streamType"), "mp4".into());

    let mut extra = Map::new();
    if audio.is_some() {
        log!(
            "debug",
            "Vimeo",
            "Selected AAC audio: {}, {}bps",
            js::to_text(codecs.as_ref().unwrap_or(&Value::Null)),
            rate.filter(|rate| !rate.is_null()).map_or_else(|| String::from("0"), js::to_text)
        );
        extra.insert(String::from("source"), "vimeo.adaptive".into());
        put(&mut extra, "bitrate", rate);
        put(&mut extra, "codecs", codecs.as_ref());
        extra.insert(String::from("segments"), count.into());
        put(&mut extra, "sampleRate", sample_rate.as_ref());
        put(&mut extra, "format", chosen.get("format"));
    } else {
        extra.insert(String::from("source"), "vimeo.video-fallback".into());
        extra.insert(String::from("segments"), count.into());
    }
    Ok(json!({"url": url, "protocol": "segmented", "format": "mp4", "playlistData": data, "additionalData": extra}))
}

fn json_body(reply: Reply) -> Result<Value, String> {
    match reply.body.as_str() {
        Some(text) => net::parse_json(text),
        None => Ok(reply.body),
    }
}

fn player_query(url: &Url, signature: &str) -> String {
    Serializer::new(String::new())
        .extend_pairs(url.query_pairs())
        .append_pair("anon_signature", signature)
        .append_pair(
            "fields",
            "type,embed_player_config_url,width,height,live.recurring_event.link,live.recurring_event.stream_privacy.unlisted_hash,player_embed_url",
        )
        .finish()
}

impl Vimeo {
    async fn oembed(&self, app: &App, id: &str, hash: Option<&str>) -> Option<Video> {
        let target = js::encode_uri_component(&page_url(id, hash));
        let url = format!("{BASE}/api/oembed.json?url={target}");
        let reply = app.net.request(&call(url, &[("Accept", "application/json")])).await.ok()?;
        let data = reply.body;
        (reply.status == 200 && js::truthy(&data["title"])).then(|| Video {
            title: data["title"].clone(),
            author: author_of(&data["author_name"]),
            duration: data["duration"].as_f64().unwrap_or_default() * 1000.0,
            artwork: data["thumbnail_url"].clone(),
        })
    }

    async fn metadata(&self, app: &App, id: &str, hash: Option<&str>) -> Option<Video> {
        if let Some(video) = self.oembed(app, id, hash).await {
            return Some(video);
        }
        let url = format!("{BASE}/api/v2/video/{id}.json");
        let reply = app.net.request(&call(url, &[("Accept", "application/json")])).await.ok()?;
        let video = &reply.body[0];
        (reply.status == 200 && js::truthy(&video["title"])).then(|| Video {
            title: video["title"].clone(),
            author: author_of(&video["user_name"]),
            duration: video["duration"].as_f64().unwrap_or_default() * 1000.0,
            artwork: coalesce([&video["thumbnail_large"], &video["thumbnail_medium"]]).clone(),
        })
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        let parsed = Url::parse(url).ok();
        let hash = parsed
            .as_ref()
            .and_then(|url| url.query_pairs().find(|(name, _)| name == "h"))
            .map(|(_, value)| value.into_owned())
            .filter(|hash| !hash.is_empty());
        let Some(id) = video_id(url) else { return Ok(empty()) };
        let Some(video) = self.metadata(app, id, hash.as_deref()).await else { return Ok(empty()) };
        let mut info = json!({
            "title": video.title,
            "author": video.author,
            "length": track::number(video.duration),
            "identifier": id,
            "isSeekable": true,
            "isStream": false,
            "uri": page_url(id, hash.as_deref()),
            "artworkUrl": video.artwork,
            "isrc": null,
            "sourceName": "vimeo",
            "position": 0,
            "details": []
        });
        if let Some(hash) = &hash {
            info["userData"] = json!({"vimeo": {"h": hash}});
        }
        Ok(json!({"loadType": "track", "data": track_of(info, json!({}))?}))
    }

    async fn page_props(&self, app: &App, id: &str) -> Loaded {
        let watch = call(
            format!("{BASE}/watch"),
            &[("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")],
        );
        let reply = app.net.request(&watch).await?;
        let Some(html) = reply.body.as_str().filter(|_| reply.status == 200) else {
            return Err(format!("Vimeo bootstrap returned HTTP {}", reply.status));
        };
        let next = regex_captures!(r#"<script\b[^>]*\bid\s*=\s*["']__NEXT_DATA__["'][^>]*>([\s\S]*?)</script>"#i, html)
            .and_then(|(_, text)| serde_json::from_str::<Value>(text).ok());
        let next = next.filter(|next| js::truthy(&next["buildId"]) && js::truthy(&next["locale"]));
        let next = next.ok_or("Vimeo Next.js bootstrap data was not found")?;
        let (build, locale) = (js::to_text(&next["buildId"]), js::to_text(&next["locale"]));
        let url = format!(
            "{BASE}/_next/data/{}/{}/{}.json",
            js::encode_uri_component(&build),
            js::encode_uri_component(&locale),
            js::encode_uri_component(id)
        );
        let referer = format!("{BASE}/watch");
        let mut data = call(
            url,
            &[
                ("Accept", "application/json"),
                ("Accept-Language", &locale),
                ("x-nextjs-data", "1"),
                ("Referer", &referer),
            ],
        );
        data.max_retries = 0;
        let page = app.net.request(&data).await?;
        let props = &page.body["pageProps"];
        if page.status != 200 || !js::truthy(props) {
            return Err(format!("Vimeo video data returned HTTP {}", page.status));
        }
        Ok(props.clone())
    }

    async fn player_config(&self, app: &App, id: &str) -> Loaded {
        let props = self.page_props(app, id).await?;
        let signature = js::at(&props, "pageMetadata.clipSignature");
        let jwt = js::at(&props, "viewerBootstrap.jwt");
        let clip = &props["clipId"];
        if !js::truthy(clip) || !js::truthy(signature) || !js::truthy(jwt) {
            return Err(String::from("Vimeo anonymous credentials were not found"));
        }
        let mut url = Url::parse(&format!("{API}/videos/{}?{PLAYER}", js::to_text(clip)))
            .map_err(|_| String::from("Invalid URL"))?;
        let query = player_query(&url, &js::to_text(signature));
        url.set_query(Some(&query));
        let authorization = format!("jwt {}", js::to_text(jwt));
        let referer = format!("{BASE}/");
        let mut api = call(
            url.as_str(),
            &[
                ("Accept", "application/vnd.vimeo.*+json;version=3.4.12"),
                ("Authorization", &authorization),
                ("Content-Type", "application/json"),
                ("Vimeo-Page", "/video/[clipId]"),
                ("Accept-Language", "en"),
                ("Referer", &referer),
            ],
        );
        api.max_retries = 0;
        let reply = app.net.request(&api).await?;
        let status = reply.status;
        let data = json_body(reply)?;
        let player = &data["embed_player_config_url"];
        if status != 200 || !js::truthy(player) {
            return Err(format!("Vimeo anonymous API returned HTTP {status}"));
        }
        let page = page_url(id, None);
        let headers = [("Accept", "application/json"), ("Referer", page.as_str()), ("Origin", BASE)];
        let config = app.net.request(&call(js::to_text(player), &headers)).await?;
        if config.status != 200 || !js::truthy(&config.body) {
            return Err(format!("Vimeo player config returned HTTP {}", config.status));
        }
        Ok(config.body)
    }

    async fn playlist(&self, app: &App, url: &str) -> Loaded {
        let reply = app.net.request(&media_call(url)).await?;
        if reply.status != 200 {
            return Err(format!("Vimeo playlist returned HTTP {}", reply.status));
        }
        segmented(url, &reply.body)
    }

    async fn stream(&self, app: &App, id: &str) -> Loaded {
        let config = self.player_config(app, id).await?;
        let files = files_of(&config).ok_or("Vimeo player config has no files")?;
        let dash = &files["dash"];
        if let Some(cdn) = pick_cdn(&dash["cdns"], &dash["default_cdn"]) {
            let url = coalesce([&cdn["url"], &cdn["avc_url"]]);
            if js::truthy(url) {
                match self.playlist(app, &js::to_text(url)).await {
                    Ok(result) => return Ok(result),
                    Err(reason) => log!("debug", "Vimeo", "DASH audio failed for {id}: {reason}"),
                }
            }
        }
        let hls = &files["hls"];
        if let Some(cdn) = pick_cdn(&hls["cdns"], &hls["default_cdn"])
            && js::truthy(&cdn["url"])
        {
            return Ok(json!({
                "url": cdn["url"],
                "protocol": "hls",
                "format": "mpegts",
                "additionalData": {"source": "vimeo.hls"}
            }));
        }
        let listed = files["progressive"].as_array().into_iter().flatten();
        let best = best_of(listed, |file| (number_of(file, &["height"]), 0.0));
        if let Some(file) = best.filter(|file| js::truthy(&file["url"])) {
            let mut extra = Map::new();
            extra.insert(String::from("source"), "vimeo.progressive".into());
            put(&mut extra, "quality", file.get("quality"));
            let height = coalesce([&file["height"], &Value::from(0)]).clone();
            extra.insert(String::from("height"), height);
            return Ok(json!({"url": file["url"], "protocol": "https", "format": "mp4", "additionalData": extra}));
        }
        Err(String::from("Vimeo player config has no playable streams"))
    }
}

impl Source for Vimeo {
    fn traits(&self) -> Traits {
        Traits { patterns: LINKS.clone(), priority: 70, ..Traits::default() }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async { true }.boxed()
    }

    fn search<'a>(&'a self, _app: &'a App, _query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async { Ok(empty()) }.boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move { self.load(app, url).await }.boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            match request.protocol {
                "hls" => {
                    let hls =
                        Hls { url: request.url.to_owned(), headers: media_call(request.url).headers, ..Hls::default() };
                    Ok(AudioStream::new(hls::open(app, hls), Some(String::from("mpegts"))))
                }
                "http" | "https" => {
                    let refusal =
                        |status| (status != 200).then(|| format!("Vimeo progressive stream returned HTTP {status}"));
                    Ok(streams::fetch(app, media_call(request.url), refusal).await?.typed("mp4"))
                }
                "segmented" => {
                    let found = self.playlist(app, request.url).await?;
                    let playlist = &found["playlistData"];
                    let text = |name: &str| playlist[name].as_str().unwrap_or_default();
                    let base = Url::parse(text("playlistUrl")).map_err(|_| String::from("Invalid URL"))?;
                    let folder = base.join(".").map_err(|_| String::from("Invalid URL"))?;
                    let calls = playlist["segments"].as_array().into_iter().flatten().map_while(|segment| {
                        let path = segment["url"].as_str().filter(|path| !path.is_empty())?;
                        if regex_is_match!("^https?://"i, path) {
                            return Some(media_call(path));
                        }
                        let joined = folder.join(&format!("{}{}{path}", text("basePath"), text("trackPath")));
                        joined.ok().map(|url| media_call(url.as_str()))
                    });
                    let init = Some(Bytes::from(lenient_base64(text("initSegment")))).filter(|init| !init.is_empty());
                    let feed = streams::chain(app, init, calls.collect(), false);
                    Ok(AudioStream::new(feed, Some(String::from("mp4"))))
                }
                protocol => Err(format!("Unsupported Vimeo protocol: {protocol}")),
            }
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move {
            if track.identifier.is_empty() {
                return Ok(super::exception("Invalid Vimeo track identifier", "fault"));
            }
            self.stream(app, &track.identifier).await.or_else(|reason| {
                log!("warn", "Vimeo", "Stream extraction failed: {reason}");
                let message = format!("Failed to extract Vimeo stream: {reason}");
                Ok(json!({"exception": {"message": message, "severity": "fault", "cause": "Upstream"}}))
            })
        }
        .boxed()
    }
}
