use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures, regex_replace_all};
use rand::Rng;
use rquickjs::{Context, Runtime};
use serde_json::{Map, Value, json};

use super::wbi::{NAV, Wbi};
use super::{Audio, Loaded, Source, Task, Traits, Want, empty, exception, track_of};
use crate::app::App;
use crate::hls::{self, Hls};
use crate::js;
use crate::log;
use crate::net::{Call, Proxy, Reply};
use crate::streams::{self, AudioStream, StreamRequest};
use crate::track::{self, TrackInfo};

static VIDEO: Lazy<Regex> = lazy_regex!(r"https?://(?:www\.)?bilibili\.com/video/(BV[a-zA-Z0-9]+|av[0-9]+)");
static BANGUMI: Lazy<Regex> = lazy_regex!(r"https?://(?:www\.)?bilibili\.com/bangumi/play/(ep|ss)([0-9]+)");
static AUDIO: Lazy<Regex> = lazy_regex!(r"https?://(?:www\.)?bilibili\.com/audio/(au|am)([0-9]+)");
static LIVE: Lazy<Regex> = lazy_regex!(r"https?://live\.bilibili\.com/([0-9]+)");
static SPACE: Lazy<Regex> = lazy_regex!(r"https?://space\.bilibili\.com/([0-9]+)");
static SHORT: Lazy<Regex> = lazy_regex!(r"^https?://b23\.tv/.+"i);
static TV_VIDEO: Lazy<Regex> =
    lazy_regex!(r"https?://(?:www\.)?bilibili\.tv/(?:[a-zA-Z]{2}/)?video/([0-9]+|BV[a-zA-Z0-9]+|av[0-9]+)");
static TV_PLAY: Lazy<Regex> =
    lazy_regex!(r"https?://(?:www\.)?bilibili\.tv/(?:[a-zA-Z]{2}/)?play/([0-9]+)(?:/([0-9]+))?");
static TV_SPACE: Lazy<Regex> = lazy_regex!(r"https?://(?:www\.)?bilibili\.tv/(?:[a-zA-Z]{2}/)?space/([0-9]+)");

const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
const SITE: &str = "https://www.bilibili.com/";
const TV: &str = "https://www.bilibili.tv/";
const API: &str = "https://api.bilibili.com";
const AUDIO_API: &str = "https://www.bilibili.com/audio/music-service-c/web";

pub struct Bilibili {
    proxy: Option<Proxy>,
    cookie: String,
    wbi: Wbi,
}

fn random(length: usize) -> String {
    const CHARS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut rng = rand::rng();
    (0..length).filter_map(|_| CHARS.get(rng.random_range(0..CHARS.len()))).map(|byte| *byte as char).collect()
}

fn object(fields: Vec<(&str, Option<Value>)>) -> Value {
    let fields = fields.into_iter().filter_map(|(key, value)| Some((key.to_owned(), value?)));
    Value::Object(fields.collect::<Map<_, _>>())
}

fn shown(record: &Value, key: &str) -> String {
    record.get(key).map_or_else(|| String::from("undefined"), js::to_text)
}

fn first<'a>(record: &'a Value, path: &str) -> &'a Value {
    let value = js::at(record, path);
    value.get(0).unwrap_or(&Value::Null)
}

fn or<'a>(record: &'a Value, key: &str, fallback: &'a str) -> Value {
    record.get(key).filter(|value| js::truthy(value)).cloned().unwrap_or_else(|| fallback.into())
}

fn text_or(record: &Value, key: &str, fallback: &str) -> String {
    js::to_text(&or(record, key, fallback))
}

fn scaled(value: Option<&Value>) -> Value {
    let number = match value {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => Some(js::parse_number(text)),
        Some(Value::Null) => Some(0.0),
        _ => None,
    };
    number.map_or(Value::Null, |number| track::number(number * 1000.0))
}

fn clock(record: &Value, key: &str) -> i64 {
    let parts: Vec<f64> = text_or(record, key, "0:0")
        .split(':')
        .map(|part| Some(js::parse_number(part)).filter(|number| number.is_finite()).unwrap_or(0.0))
        .collect();
    let seconds = match parts.as_slice() {
        [minutes, seconds] => minutes * 60.0 + seconds,
        [hours, minutes, seconds] => hours * 3600.0 + minutes * 60.0 + seconds,
        _ => 0.0,
    };
    (seconds * 1000.0) as i64
}

fn info(fields: [Option<Value>; 6], stream: bool) -> Value {
    let [identifier, author, length, title, uri, artwork] = fields;
    object(vec![
        ("identifier", identifier),
        ("isSeekable", Some((!stream).into())),
        ("author", author),
        ("length", length),
        ("isStream", Some(stream.into())),
        ("position", Some(0.into())),
        ("title", title),
        ("uri", uri),
        ("artworkUrl", artwork),
        ("isrc", Some(Value::Null)),
        ("sourceName", Some("bilibili".into())),
    ])
}

fn text(value: impl Into<String>) -> Option<Value> {
    Some(Value::String(value.into()))
}

fn loaded(track: Value) -> Value {
    json!({"loadType": "track", "data": track})
}

fn playlist(name: Option<Value>, tracks: Vec<Value>) -> Value {
    let info = object(vec![("name", name), ("selectedTrack", Some(0.into()))]);
    json!({"loadType": "playlist", "data": {"info": info, "tracks": tracks, "pluginInfo": {}}})
}

fn faulted(message: String) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": "fault"}})
}

fn succeeded(body: &Value) -> bool {
    body.get("code").and_then(Value::as_f64) == Some(0.0)
}

fn results(body: &Value) -> &[Value] {
    js::at(body, "data.result").as_array().map_or(&[], Vec::as_slice)
}

fn videos(results: &[Value]) -> &[Value] {
    let Some(head) = results.first() else { return &[] };
    if head["type"] == "video" {
        return results;
    }
    let section = results.iter().find(|section| section["result_type"] == "video");
    section.and_then(|section| section["data"].as_array()).map_or(&[], Vec::as_slice)
}

fn found(item: &Value) -> Loaded {
    let bvid = text_or(item, "bvid", "");
    let title = text_or(item, "title", "Unknown");
    let picture = text_or(item, "pic", "");
    let picture = if picture.starts_with("//") { format!("https:{picture}") } else { picture };
    let info = info(
        [
            text(bvid.as_str()),
            text(text_or(item, "author", "Unknown")),
            Some(clock(item, "duration").into()),
            text(regex_replace_all!("<[^>]*>", &title, "").into_owned()),
            text(text_or(item, "arcurl", &format!("{SITE}video/{bvid}"))),
            text(picture),
        ],
        false,
    );
    let plugin = object(vec![("aid", item.get("aid").cloned()), ("cid", Some(or_zero(item, "cid")))]);
    track_of(info, plugin)
}

fn or_zero(record: &Value, key: &str) -> Value {
    record.get(key).filter(|value| js::truthy(value)).cloned().unwrap_or_else(|| 0.into())
}

fn whole_video(video: &Value) -> Loaded {
    let bvid = shown(video, "bvid");
    let info = info(
        [
            video.get("bvid").cloned(),
            js::at(video, "owner").get("name").cloned(),
            Some(scaled(video.get("duration"))),
            video.get("title").cloned(),
            text(format!("{SITE}video/{bvid}")),
            video.get("pic").cloned(),
        ],
        false,
    );
    let plugin = object(vec![
        ("aid", video.get("aid").cloned()),
        ("cid", video.get("cid").cloned()),
        ("bvid", video.get("bvid").cloned()),
    ]);
    track_of(info, plugin)
}

fn page_track(video: &Value, page: &Value) -> Loaded {
    let identifier = format!("{}?p={}", shown(video, "bvid"), shown(page, "page"));
    let info = info(
        [
            text(identifier.as_str()),
            js::at(video, "owner").get("name").cloned(),
            Some(scaled(page.get("duration"))),
            text(format!("{} - {}", shown(video, "title"), shown(page, "part"))),
            text(format!("{SITE}video/{identifier}")),
            video.get("pic").cloned(),
        ],
        false,
    );
    let plugin = object(vec![
        ("aid", video.get("aid").cloned()),
        ("cid", page.get("cid").cloned()),
        ("bvid", video.get("bvid").cloned()),
        ("page", page.get("page").cloned()),
    ]);
    track_of(info, plugin)
}

fn episode(episode: &Value, season: Option<&Value>) -> Loaded {
    let title = match episode.get("long_title").filter(|long| js::truthy(long)) {
        Some(long) => text(format!("{} - {}", shown(episode, "title"), js::to_text(long))),
        None => episode.get("title").cloned(),
    };
    let info = info(
        [
            text(format!("ep{}", shown(episode, "id"))),
            season.cloned(),
            episode.get("duration").cloned(),
            title,
            episode.get("link").cloned(),
            episode.get("cover").cloned(),
        ],
        false,
    );
    let plugin = object(vec![
        ("aid", episode.get("aid").cloned()),
        ("cid", episode.get("cid").cloned()),
        ("ep_id", episode.get("id").cloned()),
        ("bvid", episode.get("bvid").cloned()),
    ]);
    track_of(info, plugin)
}

fn song(song: &Value) -> Loaded {
    let id = shown(song, "id");
    let info = info(
        [
            text(format!("au{id}")),
            song.get("uname").cloned(),
            Some(scaled(song.get("duration"))),
            song.get("title").cloned(),
            text(format!("{SITE}audio/au{id}")),
            song.get("cover").cloned(),
        ],
        false,
    );
    track_of(info, object(vec![("sid", song.get("id").cloned()), ("type", text("audio"))]))
}

fn upload(item: &Value) -> Loaded {
    let bvid = text_or(item, "bvid", "");
    let info = info(
        [
            text(bvid.as_str()),
            text(text_or(item, "author", "Unknown")),
            Some(clock(item, "length").into()),
            text(text_or(item, "title", "Unknown")),
            text(format!("{SITE}video/{bvid}")),
            text(text_or(item, "pic", "")),
        ],
        false,
    );
    let plugin =
        object(vec![("aid", item.get("aid").cloned()), ("bvid", item.get("bvid").cloned()), ("cid", Some(0.into()))]);
    track_of(info, plugin)
}

fn tv_video(state: &Value) -> Loaded {
    let archive = js::at(state, "ugc.archive");
    if !js::truthy(archive) {
        return Ok(empty());
    }
    let aid = shown(archive, "aid");
    let info = info(
        [
            text(format!("tv:{aid}")),
            Some(or(js::at(archive, "uploader"), "name", "Unknown")),
            Some(scaled(Some(&or_zero(archive, "duration")))),
            Some(or(archive, "title", "Unknown")),
            text(format!("{TV}en/video/{aid}")),
            Some(or(archive, "cover", "")),
        ],
        false,
    );
    let plugin = object(vec![("aid", archive.get("aid").cloned()), ("isBilibiliTv", Some(true.into()))]);
    Ok(loaded(track_of(info, plugin)?))
}

fn tv_season(state: &Value, linked: &str) -> Loaded {
    let season = js::at(state, "ogv.season");
    let listed = js::at(first(state, "ogv.sectionsList"), "episodes").as_array().filter(|list| !list.is_empty());
    let Some(episodes) = listed else { return Ok(empty()) };
    let id = text_or(season, "season_id", linked);
    let title = text_or(season, "title", "Bilibili Season");
    let tracks = episodes.iter().map(|entry| {
        let name = entry.get("title_display").filter(|name| js::truthy(name));
        let name = name.map_or_else(|| text_or(entry, "short_title_display", "Episode"), js::to_text);
        let episode_id = shown(entry, "episode_id");
        let cover = entry.get("cover").filter(|cover| js::truthy(cover)).cloned();
        let info = info(
            [
                text(format!("tv:ep:{episode_id}")),
                text(title.as_str()),
                Some(0.into()),
                text(format!("{title} - {name}")),
                text(format!("{TV}en/play/{id}/{episode_id}")),
                Some(cover.unwrap_or_else(|| or(season, "cover", ""))),
            ],
            false,
        );
        let plugin = object(vec![
            ("ep_id", entry.get("episode_id").cloned()),
            ("isBilibiliTv", Some(true.into())),
            ("type", text("ogv")),
        ]);
        track_of(info, plugin)
    });
    Ok(playlist(text(title.as_str()), tracks.collect::<Result<_, _>>()?))
}

fn tv_space(state: &Value) -> Loaded {
    let listed = js::at(state, "space.spaceVideo.videoList").as_array().filter(|list| !list.is_empty());
    let Some(videos) = listed else { return Ok(empty()) };
    let author = text_or(videos.first().map_or(&Value::Null, |video| &video["author"]), "nickname", "Unknown");
    let tracks = videos.iter().map(|item| {
        let aid = shown(item, "aid");
        let info = info(
            [
                text(format!("tv:{aid}")),
                Some(or(&item["author"], "nickname", &author)),
                Some(clock(item, "duration").into()),
                Some(or(item, "title", "Unknown")),
                text(format!("{TV}en/video/{aid}")),
                Some(or(item, "cover", "")),
            ],
            false,
        );
        let plugin = object(vec![("aid", item.get("aid").cloned()), ("isBilibiliTv", Some(true.into()))]);
        track_of(info, plugin)
    });
    Ok(playlist(text(format!("Uploads by {author}")), tracks.collect::<Result<_, _>>()?))
}

fn evaluated(literal: &str) -> Option<Value> {
    let runtime = Runtime::new().ok()?;
    let context = Context::full(&runtime).ok()?;
    let script = format!("var window = {{}};\nwindow.__initialState = {literal}");
    context.with(|ctx| {
        ctx.eval::<(), _>(script).ok()?;
        let state: String = ctx.eval("JSON.stringify(window.__initialState) ?? 'null'").ok()?;
        serde_json::from_str(&state).ok()
    })
}

fn stream(url: String, protocol: &str, format: &str, headers: Value) -> Value {
    json!({"url": url, "protocol": protocol, "format": format, "additionalData": {"headers": headers}})
}

fn live_format(streams: &[Value]) -> Option<(&Value, String, &'static str)> {
    let flv = streams.iter().filter(|stream| stream["protocol_name"] == "http_stream").find_map(|stream| {
        let format = stream["format"].as_array()?.iter().find(|format| format["format_name"] == "flv")?;
        format["codec"].get(0)
    });
    if let Some(codec) = flv {
        return Some((codec, String::from("flv"), "http"));
    }
    streams.iter().find_map(|stream| {
        let format = stream["format"].get(0)?;
        let codec = format["codec"].get(0)?;
        let name = match &format["format_name"] {
            name if name == "ts" => String::from("mpegts"),
            name => js::to_text(name),
        };
        let protocol = if stream["protocol_name"] == "http_hls" { "hls" } else { "http" };
        Some((codec, name, protocol))
    })
}

impl Bilibili {
    pub fn new(config: &Value) -> Self {
        let proxy = js::at(config, "network.proxy");
        let proxy = proxy["url"].as_str().filter(|url| !url.is_empty()).map(|url| {
            let text = |name: &str| proxy[name].as_str().unwrap_or_default().to_owned();
            Proxy { url: url.to_owned(), kind: None, username: text("username"), password: text("password") }
        });
        let session = config.get("sessdata").filter(|value| js::truthy(value));
        let base = format!("buvid3={}; buvid4={}; CURRENT_FNVAL=4048", random(32), random(36));
        let cookie = session.map_or(base.clone(), |session| format!("{base}; SESSDATA={}", js::to_text(session)));
        Self { proxy, cookie, wbi: Wbi::default() }
    }

    fn call(&self, url: &str, referer: &str) -> Call {
        Call::get(url).header("User-Agent", AGENT).header("Referer", referer).via(self.proxy.clone())
    }

    fn signed_in(&self, url: &str, referer: &str) -> Call {
        self.call(url, referer).header("Cookie", self.cookie.as_str())
    }

    async fn body(&self, app: &App, url: &str) -> Result<Value, String> {
        Ok(app.net.request(&self.signed_in(url, SITE)).await?.body)
    }

    async fn tv(&self, app: &App, url: &str) -> Result<Reply, String> {
        app.net.request(&self.call(url, TV).http1()).await
    }

    async fn signature(&self, app: &App, params: &[(&str, String)]) -> Result<String, String> {
        self.wbi.sign(app, &self.signed_in(NAV, SITE), params).await
    }

    async fn find(&self, app: &App, query: &str) -> Loaded {
        let keyword = js::encode_uri_component(query);
        let referer = "https://search.bilibili.com/";
        let url = format!("{API}/x/web-interface/search/type?search_type=video&keyword={keyword}");
        let mut body = app.net.request(&self.signed_in(&url, referer)).await?.body;
        if results(&body).is_empty() {
            let url = format!("{API}/x/web-interface/search/all/v2?keyword={keyword}");
            body = app.net.request(&self.signed_in(&url, referer)).await?.body;
        }
        let videos = videos(results(&body));
        if videos.is_empty() {
            return Ok(empty());
        }
        let limit = app.setting("search.maxResults").as_f64().filter(|n| *n > 0.0 && n.fract() == 0.0);
        let limit = limit.unwrap_or(10.0) as usize;
        let tracks = videos.iter().take(limit).map(found).collect::<Result<Vec<_>, _>>()?;
        Ok(json!({"loadType": "search", "data": tracks}))
    }

    async fn expanded(&self, app: &App, url: &str) -> String {
        let mut call = Call::get(url).header("User-Agent", AGENT).header("Referer", SITE).via(self.proxy.clone());
        call = call.timeout(5000);
        call.max_redirects = 3;
        match app.net.request(&call).await {
            Ok(reply) => {
                let found = reply.body.as_str().and_then(|body| {
                    let (_, link) = regex_captures!(r#"rel=["']canonical["'][^>]+href=["']([^"']+)["']"#, body)?;
                    Some(link.to_owned())
                });
                found.unwrap_or_else(|| url.to_owned())
            }
            Err(reason) => {
                log!("warn", "Bilibili", "Short URL resolution failed: {reason}");
                url.to_owned()
            }
        }
    }

    async fn tv_state(&self, app: &App, url: &str) -> Value {
        let call = self.call(url, TV).header("Accept-Language", "en-US,en;q=0.9").http1();
        let Ok(reply) = app.net.request(&call).await else { return Value::Null };
        let found = regex_captures!(r"<script>\s*window\.__initialState\s*=\s*([\s\S]*?)</script>"i, reply.text());
        found.and_then(|(_, literal)| evaluated(literal)).unwrap_or_default()
    }

    async fn video(&self, app: &App, id: &str, page: usize) -> Loaded {
        let query = match id.strip_prefix("BV") {
            Some(_) => format!("bvid={id}"),
            None => format!("aid={}", id.get(2..).unwrap_or_default()),
        };
        let body = self.body(app, &format!("{API}/x/web-interface/view?{query}")).await?;
        if !succeeded(&body) {
            return Err(format!("API Error: {}", text_or(&body, "message", "Video not found")));
        }
        let data = &body["data"];
        if !js::truthy(data) {
            return Err(String::from("No data returned from video API."));
        }
        let pages = data["pages"].as_array().map_or(&[][..], Vec::as_slice);
        if pages.len() > 1 {
            if page == 0 {
                let tracks = pages.iter().map(|page| page_track(data, page)).collect::<Result<_, _>>()?;
                return Ok(playlist(data.get("title").cloned(), tracks));
            }
            if let Some(page) = pages.get(page - 1) {
                return Ok(loaded(page_track(data, page)?));
            }
        }
        Ok(loaded(whole_video(data)?))
    }

    async fn bangumi(&self, app: &App, kind: &str, id: &str) -> Loaded {
        let key = if kind == "ep" { "ep_id" } else { "season_id" };
        let body = self.body(app, &format!("{API}/pgc/view/web/season?{key}={id}")).await?;
        if !succeeded(&body) {
            return Err(format!("Bangumi API Error: {}", shown(&body, "message")));
        }
        let result = &body["result"];
        if !js::truthy(result) {
            return Err(String::from("No result returned from bangumi API."));
        }
        let Some(episodes) = result["episodes"].as_array() else {
            return Err(String::from("Cannot read properties of undefined (reading 'map')"));
        };
        let season = result.get("season_title");
        let mut tracks = episodes.iter().map(|entry| episode(entry, season)).collect::<Result<Vec<_>, _>>()?;
        if kind == "ep"
            && let Some(at) = tracks.iter().position(|track| shown(&track["pluginInfo"], "ep_id") == id)
        {
            return Ok(loaded(tracks.swap_remove(at)));
        }
        Ok(playlist(season.cloned(), tracks))
    }

    async fn audio(&self, app: &App, kind: &str, id: &str) -> Loaded {
        if kind == "au" {
            let body = self.body(app, &format!("{AUDIO_API}/song/info?sid={id}")).await?;
            if !succeeded(&body) {
                return Err(format!("Audio API Error: {}", shown(&body, "msg")));
            }
            if !js::truthy(&body["data"]) {
                return Err(String::from("No data returned from audio API."));
            }
            return Ok(loaded(song(&body["data"])?));
        }
        let album = self.body(app, &format!("{AUDIO_API}/song/of-menu?sid={id}&pn=1&ps=100")).await?;
        if !succeeded(&album) {
            return Err(format!("Album API Error: {}", shown(&album, "msg")));
        }
        let songs = js::at(&album, "data.data").as_array().into_iter().flatten();
        let tracks = songs.map(song).collect::<Result<Vec<_>, _>>()?;
        let menu = self.body(app, &format!("{AUDIO_API}/menu/info?sid={id}")).await?;
        Ok(playlist(Some(or(&menu["data"], "title", "Bilibili Album")), tracks))
    }

    async fn room(&self, app: &App, id: &str) -> Loaded {
        let url = format!("https://api.live.bilibili.com/room/v1/Room/get_info?room_id={id}");
        let body = self.body(app, &url).await?;
        if !succeeded(&body) {
            return Err(format!("Live API Error: {}", shown(&body, "msg")));
        }
        let data = &body["data"];
        if data["live_status"].as_f64() != Some(1.0) {
            return Err(String::from("Room is not live."));
        }
        let room = shown(data, "room_id");
        let info = info(
            [
                text(format!("live{room}")),
                text(format!("Room {room}")),
                Some(0.into()),
                data.get("title").cloned(),
                text(format!("https://live.bilibili.com/{room}")),
                data.get("user_cover").cloned(),
            ],
            true,
        );
        let plugin = object(vec![("room_id", data.get("room_id").cloned()), ("type", text("live"))]);
        Ok(loaded(track_of(info, plugin)?))
    }

    async fn uploads(&self, app: &App, mid: &str) -> Loaded {
        let params = [
            ("mid", mid.to_owned()),
            ("ps", String::from("30")),
            ("tid", String::from("0")),
            ("keyword", String::new()),
            ("order", String::from("pubdate")),
        ];
        let query = self.signature(app, &params).await?;
        let body = self.body(app, &format!("{API}/x/space/wbi/arc/search?{query}")).await?;
        if !succeeded(&body) {
            return Err(format!("Space API Error: {}", shown(&body, "message")));
        }
        let listed = js::at(&body, "data.list.vlist").as_array().filter(|list| !list.is_empty());
        let Some(list) = listed else { return Ok(empty()) };
        let tracks = list.iter().map(upload).collect::<Result<Vec<_>, _>>()?;
        let author = text_or(list.first().unwrap_or(&Value::Null), "author", "Unknown");
        Ok(playlist(text(format!("Uploads by {author}")), tracks))
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        if TV_VIDEO.is_match(url) {
            return tv_video(&self.tv_state(app, url).await);
        }
        if let Some(found) = TV_PLAY.captures(url) {
            return tv_season(&self.tv_state(app, url).await, found.get(1).map_or("", |id| id.as_str()));
        }
        if TV_SPACE.is_match(url) {
            return tv_space(&self.tv_state(app, url).await);
        }
        let group = |pattern: &Regex, index: usize| {
            pattern.captures(url).and_then(|found| found.get(index)).map(|group| group.as_str().to_owned())
        };
        if let Some(id) = group(&VIDEO, 1) {
            let page = regex_captures!(r"[?&]p=([0-9]+)", url).and_then(|(_, page)| page.parse().ok());
            return self.video(app, &id, page.unwrap_or(0)).await;
        }
        if let (Some(kind), Some(id)) = (group(&BANGUMI, 1), group(&BANGUMI, 2)) {
            return self.bangumi(app, &kind, &id).await;
        }
        if let (Some(kind), Some(id)) = (group(&AUDIO, 1), group(&AUDIO, 2)) {
            return self.audio(app, &kind, &id).await;
        }
        if let Some(id) = group(&LIVE, 1) {
            return self.room(app, &id).await;
        }
        match group(&SPACE, 1) {
            Some(id) => self.uploads(app, &id).await,
            None => Ok(empty()),
        }
    }

    async fn tv_stream(&self, app: &App, identifier: &str) -> Loaded {
        let id = match identifier.strip_prefix("tv:ep:").filter(|id| !id.is_empty()) {
            Some(episode) => format!("ep_id={episode}"),
            None => format!("aid={}", identifier.replacen("tv:", "", 1)),
        };
        let query = format!("playurl?{id}&device=wap&platform=web&qn=64&s_locale=en_US&type=0");
        let web = self.tv(app, &format!("https://api.bilibili.tv/intl/gateway/web/{query}")).await?.body;
        let audio = first(&web, "data.playurl.audio_resource");
        let video = first(&web, "data.playurl.video");
        let candidates = [&audio["url"], first(audio, "backup_url"), &first(video, "video_resource")["url"]];
        let mut url = candidates.into_iter().find(|url| js::truthy(url)).map(js::to_text);
        if url.is_none() {
            let mobile = self.tv(app, &format!("https://api.bilibili.tv/intl/gateway/m/{query}")).await?.body;
            let listed = first(&mobile, "data.result.video_info.stream_list");
            let segment = &first(listed, "durl_video.segment")["url"];
            url = Some(segment).filter(|url| js::truthy(url)).map(js::to_text);
        }
        let Some(url) = url else {
            let reason = text_or(&web, "message", "No stream available");
            return Err(format!("Failed to get Bilibili TV stream: {reason}"));
        };
        let format = if url.contains(".m4s") || url.contains(".m4a") { "m4a" } else { "mp4" };
        Ok(stream(url, "https", format, json!({"User-Agent": AGENT, "Referer": TV})))
    }

    async fn audio_stream(&self, app: &App, identifier: &str) -> Loaded {
        let sid = identifier.replacen("au", "", 1);
        let body = self.body(app, &format!("{AUDIO_API}/url?sid={sid}")).await?;
        let url = first(&body, "data.cdns");
        if !succeeded(&body) || !js::truthy(url) {
            return Err(String::from("Failed to get audio stream."));
        }
        Ok(json!({"url": url, "protocol": "https", "format": "mp3"}))
    }

    async fn live_stream(&self, app: &App, identifier: &str) -> Loaded {
        let room = identifier.replacen("live", "", 1);
        let url = format!(
            "https://api.live.bilibili.com/xlive/web-room/v2/index/getRoomPlayInfo?room_id={room}&protocol=0,1&format=0,2&codec=0,1&qn=10000&platform=web&pt=web&no_playurl=0&mask=0"
        );
        let body = self.body(app, &url).await?;
        if !succeeded(&body) || !js::truthy(js::at(&body, "data.playurl_info")) {
            return Err(String::from("Failed to get live stream info."));
        }
        let streams = js::at(&body, "data.playurl_info.playurl.stream").as_array();
        let chosen = streams.and_then(|streams| live_format(streams));
        let target = chosen.and_then(|(codec, format, protocol)| {
            let host = codec["url_info"].get(0)?;
            let url = format!("{}{}{}", shown(host, "host"), shown(codec, "base_url"), shown(host, "extra"));
            Some((url, format, protocol))
        });
        let Some((url, format, protocol)) = target else {
            return Err(String::from("No supported stream format found."));
        };
        let referer = format!("https://live.bilibili.com/{room}");
        let headers = json!({"User-Agent": AGENT, "Referer": referer, "Cookie": self.cookie});
        Ok(stream(url, protocol, &format, headers))
    }

    async fn video_stream(&self, app: &App, identifier: &str) -> Loaded {
        let bvid = identifier.split('?').next().unwrap_or_default();
        let body = self.body(app, &format!("{API}/x/web-interface/view?bvid={bvid}")).await?;
        if !succeeded(&body) || !js::truthy(&body["data"]) {
            return Err(String::from("Failed to fetch video metadata for stream."));
        }
        let data = &body["data"];
        let number = regex_captures!(r"\?p=([0-9]+)", identifier).and_then(|(_, page)| page.parse::<f64>().ok());
        let number = number.unwrap_or(1.0);
        let mut pages = data["pages"].as_array().into_iter().flatten();
        let page = pages.find(|page| page["page"].as_f64() == Some(number));
        let cid = match &page.unwrap_or(data)["cid"] {
            Value::Null => String::new(),
            cid => js::to_text(cid),
        };
        let params = [("bvid", bvid.to_owned()), ("cid", cid), ("qn", "120".to_owned()), ("fnval", "16".to_owned())];
        let query = self.signature(app, &params).await?;
        let body = self.body(app, &format!("{API}/x/player/wbi/playurl?{query}")).await?;
        if !succeeded(&body) || !js::truthy(&body["data"]) {
            return Err(format!("Playurl API Error: {}", shown(&body, "message")));
        }
        let data = &body["data"];
        let address = |entry: &Value| {
            [&entry["base_url"], first(entry, "backup_url")].into_iter().find(|url| js::truthy(url)).map(js::to_text)
        };
        let dash = &data["dash"];
        let picked = if js::truthy(dash) {
            match (dash["audio"].get(0), dash["video"].get(0)) {
                (Some(audio), _) => address(audio).map(|url| (url, "m4a")),
                (None, video) => video.and_then(address).map(|url| (url, "mp4")),
            }
        } else {
            let url = data["durl"].get(0).map(|entry| &entry["url"]).filter(|url| js::truthy(url));
            url.map(|url| (js::to_text(url), "mp4"))
        };
        let Some((url, format)) = picked else { return Err(String::from("No playable stream found.")) };
        let headers = json!({"User-Agent": AGENT, "Referer": SITE, "Cookie": self.cookie});
        Ok(stream(url, "https", format, headers))
    }
}

impl Source for Bilibili {
    fn traits(&self) -> Traits {
        let patterns = [&VIDEO, &BANGUMI, &AUDIO, &LIVE, &SPACE, &SHORT, &TV_VIDEO, &TV_PLAY, &TV_SPACE];
        Traits {
            search_terms: &["bilisearch", "bilibili"],
            patterns: patterns.into_iter().map(|pattern| Regex::clone(pattern)).collect(),
            priority: 100,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async {
            log!("info", "Sources", "Loaded Bilibili source (Video, Audio, Live, Space, Lyrics, Login).");
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move { self.find(app, query).await.or_else(|reason| Ok(faulted(reason))) }.boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            let url = match url.contains("b23.tv") {
                true => self.expanded(app, url).await,
                false => url.to_owned(),
            };
            self.load(app, &url).await.or_else(|reason| Ok(faulted(reason)))
        }
        .boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let headers = |own: &Value| {
                let mut call = self.call(request.url, SITE);
                for (name, value) in own.as_object().into_iter().flatten() {
                    call = call.header(name, js::to_text(value));
                }
                call
            };
            if request.protocol == "hls" || request.url.contains(".m3u8") {
                let hls = Hls {
                    url: request.url.to_owned(),
                    headers: headers(&Value::Null).headers,
                    proxy: self.proxy.clone(),
                    start: request.start,
                    ..Hls::default()
                };
                return Ok(AudioStream::new(hls::open(app, hls), Some(String::from("mpegts"))));
            }
            let kind = if request.url.contains(".flv") { "flv" } else { "mp4" };
            let call = headers(js::at(request.data, "headers")).http1();
            Ok(streams::fetch(app, call, streams::any).await?.typed(kind))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move {
            let identifier = track.identifier.as_str();
            let answer = if identifier.starts_with("tv:") {
                self.tv_stream(app, identifier).await
            } else if identifier.starts_with("au") {
                self.audio_stream(app, identifier).await
            } else if identifier.starts_with("live") {
                self.live_stream(app, identifier).await
            } else {
                self.video_stream(app, identifier).await
            };
            answer.or_else(|reason| Ok(exception(&reason, "fault")))
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_state_is_read_as_a_script() {
        let state = evaluated("(function(a){return {ugc:{archive:{aid:a}}}}(\"7\"));");
        assert_eq!(state, Some(json!({"ugc": {"archive": {"aid": "7"}}})));
    }

    #[test]
    fn clock_text_becomes_milliseconds() {
        assert_eq!(clock(&json!({"duration": "1:02:03"}), "duration"), 3_723_000);
        assert_eq!(clock(&json!({"duration": "x:30"}), "duration"), 30_000);
        assert_eq!(clock(&json!({}), "duration"), 0);
    }
}
