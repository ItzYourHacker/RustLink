use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex};
use serde_json::{Map, Value, json};

use super::{Audio, Loaded, Source, Task, Traits, Want, empty, found_tracks, info_of, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::matching;
use crate::net::{Call, Payload, Reply};
use crate::streams::{self, StreamRequest};
use crate::track::TrackInfo;

static TRACK: Lazy<Regex> = lazy_regex!(r"^https?://(?:www\.)?music\.163\.com/?#?/song\?id=([0-9]+)");
static ALBUM: Lazy<Regex> = lazy_regex!(r"^https?://(?:www\.)?music\.163\.com/?#?/album\?id=([0-9]+)");
static PLAYLIST: Lazy<Regex> = lazy_regex!(r"^https?://(?:www\.)?music\.163\.com/?#?/playlist\?id=([0-9]+)");
static ARTIST: Lazy<Regex> = lazy_regex!(r"^https?://(?:www\.)?music\.163\.com/?#?/artist\?id=([0-9]+)");
const STREAM_URL: &str = "https://music.163.com/song/media/outer/url?id=";
const BROWSER: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

pub struct Netease;

fn read(url: String) -> Call {
    Call::get(url)
        .header("User-Agent", BROWSER)
        .header("Referer", "http://music.163.com")
        .header("Accept", "application/json, text/plain, */*")
        .header("Accept-Encoding", "identity")
        .http1()
}

fn problem(message: &str, severity: &str) -> Value {
    json!({"exception": {"message": message, "severity": severity}})
}

fn parsed(body: &Value) -> Option<Value> {
    match body {
        Value::Object(_) => Some(body.clone()),
        Value::String(text) => serde_json::from_str::<Value>(text).ok().filter(Value::is_object),
        _ => None,
    }
}

fn either<'a>(value: &'a Value, first: &str, second: &str) -> Option<&'a Value> {
    Some(js::at(value, first))
        .filter(|v| js::truthy(v))
        .or_else(|| Some(js::at(value, second)).filter(|v| js::truthy(v)))
}

fn named(value: &Value, path: &str, fallback: &str) -> String {
    let name = js::at(value, path);
    if js::truthy(name) { js::to_text(name) } else { fallback.to_owned() }
}

fn songs(list: &Value) -> impl Iterator<Item = &Value> {
    list.as_array().into_iter().flatten().filter(|song| song.is_object())
}

fn artists(song: &Value) -> String {
    let list = song.get("artists").and_then(Value::as_array).or_else(|| song.get("ar").and_then(Value::as_array));
    match list.filter(|list| !list.is_empty()) {
        Some(list) => list.iter().map(|artist| named(artist, "name", "Unknown")).collect::<Vec<_>>().join(", "),
        None => named(song, "artist.name", "Unknown"),
    }
}

fn entry(info: Value, plugin: Value) -> Result<Value, String> {
    let encoded = track_of(info.clone(), plugin.clone())?["encoded"].take();
    Ok(json!({"encoded": encoded, "info": info, "pluginInfo": plugin}))
}

fn song_track(song: &Value, uri: &str) -> Result<Value, String> {
    let id = Some(js::at(song, "id")).filter(|id| js::truthy(id));
    let length = either(song, "duration", "dt").cloned().unwrap_or_else(|| 0.into());
    let info = json!({
        "identifier": id.map_or_else(|| uri.to_owned(), js::to_text),
        "isSeekable": true,
        "author": artists(song),
        "length": length,
        "isStream": false,
        "position": 0,
        "title": named(song, "name", "Unknown"),
        "uri": uri,
        "artworkUrl": either(song, "album.picUrl", "al.picUrl"),
        "isrc": null,
        "sourceName": "netease"
    });
    entry(info, json!({"neteaseId": id.map(js::to_text).unwrap_or_default()}))
}

fn collection_track(title: String, author: String, url: &str, kind: &str) -> Result<Value, String> {
    let info = json!({
        "identifier": url,
        "isSeekable": false,
        "author": author,
        "length": 0,
        "isStream": false,
        "position": 0,
        "title": title,
        "uri": url,
        "artworkUrl": null,
        "isrc": null,
        "sourceName": "netease"
    });
    entry(info, json!({"type": kind}))
}

fn limit(app: &App) -> String {
    let configured = Some(app.setting("search.maxResults")).filter(|value| js::truthy(value));
    configured.map_or_else(|| String::from("10"), js::to_text)
}

fn answered(reply: &Reply) -> Option<Value> {
    parsed(&reply.body).filter(|_| reply.error.is_none() && reply.status == 200)
}

impl Netease {
    async fn details(&self, app: &App, ids: &[String]) -> Map<String, Value> {
        let Some(first) = ids.first() else { return Map::new() };
        let url = format!("https://music.163.com/api/song/detail/?id={first}&ids=[{}]", ids.join(","));
        let body = app.net.request(&read(url)).await.ok().and_then(|reply| answered(&reply));
        let Some(body) = body else { return Map::new() };
        songs(js::at(&body, "songs")).filter_map(|song| Some((js::to_text(song.get("id")?), song.clone()))).collect()
    }

    async fn find(&self, app: &App, query: &str, kind: &str) -> Loaded {
        let code = match kind {
            "track" => "1",
            "album" => "10",
            "artist" => "100",
            "playlist" => "1000",
            _ => "undefined",
        };
        let body = format!("s={}&limit={}&type={code}&offset=0", js::encode_uri_component(query), limit(app));
        let mut call = Call::new(http::Method::POST, "https://music.163.com/api/search/get/")
            .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64)")
            .header("Referer", "http://music.163.com")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Cookie", "appver=2.0.2; os=pc;")
            .plain()
            .http1();
        call.payload = Payload::Text(body);
        let reply = app.net.request(&call).await?;
        let Some(body) = answered(&reply) else {
            let status = if reply.status == 0 { String::from("unknown") } else { reply.status.to_string() };
            return Ok(problem(&format!("Netease search failed: {status}"), "fault"));
        };
        let list = |name: &str| body["result"][name].as_array().cloned().unwrap_or_default();
        let collect = |name: &str, owner: Option<&str>, fallback: &str| {
            list(&format!("{name}s"))
                .iter()
                .map(|item| {
                    let title = named(item, "name", fallback);
                    let author = owner.map_or_else(|| String::from("Netease"), |path| named(item, path, "Unknown"));
                    let url = format!(
                        "https://music.163.com/#/{name}?id={}",
                        item.get("id").map_or_else(|| String::from("undefined"), js::to_text)
                    );
                    collection_track(title, author, &url, name)
                })
                .collect::<Result<Vec<_>, _>>()
        };
        let mut results = match kind {
            "album" => collect("album", Some("artist.name"), "Unknown Album")?,
            "artist" => collect("artist", None, "Unknown Artist")?,
            "playlist" => collect("playlist", Some("creator.nickname"), "Unknown Playlist")?,
            _ => songs(&body["result"]["songs"])
                .map(|song| {
                    let id = song.get("id").map_or_else(|| String::from("undefined"), js::to_text);
                    song_track(song, &format!("https://music.163.com/song?id={id}"))
                })
                .collect::<Result<Vec<_>, _>>()?,
        };
        if kind == "track" && !results.is_empty() {
            let ids: Vec<String> = results.iter().map(|item| js::to_text(&item["info"]["identifier"])).collect();
            let details = self.details(app, &ids).await;
            for item in &mut results {
                let detail = details.get(&js::to_text(&item["info"]["identifier"]));
                let artwork = detail.map(|detail| js::at(detail, "album.picUrl")).filter(|url| js::truthy(url));
                if let Some(artwork) = artwork.filter(|artwork| **artwork != item["info"]["artworkUrl"]) {
                    let mut info = item["info"].clone();
                    info["artworkUrl"] = artwork.clone();
                    *item = entry(info, item["pluginInfo"].clone())?;
                }
            }
        }
        Ok(if results.is_empty() { empty() } else { json!({"loadType": "search", "data": results}) })
    }

    async fn route(&self, app: &App, url: &str) -> Loaded {
        let id = |pattern: &Regex| pattern.captures(url).and_then(|found| found.get(1)).map(|m| m.as_str().to_owned());
        let (kind, id) = match (id(&TRACK), id(&ALBUM), id(&PLAYLIST), id(&ARTIST)) {
            (Some(id), ..) => ("track", id),
            (_, Some(id), ..) => ("album", id),
            (_, _, Some(id), _) => ("playlist", id),
            (.., Some(id)) => ("artist", id),
            _ => return Ok(empty()),
        };
        let target = match kind {
            "track" => format!("https://music.163.com/api/song/detail/?id={id}&ids=[{id}]"),
            "album" => format!("https://music.163.com/api/album?id={id}"),
            "playlist" => format!("https://music.163.com/api/playlist/detail?id={id}"),
            _ => format!("https://music.163.com/api/artist/top?id={id}&limit={}&offset=0&total=false", limit(app)),
        };
        let reply = app.net.request(&read(target)).await?;
        let Some(body) = answered(&reply) else {
            let reason = reply
                .error
                .unwrap_or_else(|| if reply.status == 0 { String::from("unknown") } else { reply.status.to_string() });
            return Ok(problem(&format!("Failed to fetch Netease {kind}: {reason}"), "fault"));
        };
        let playlist = either(&body, "result", "playlist").unwrap_or(&Value::Null);
        let list = match kind {
            "track" => {
                let Some(song) = body["songs"].get(0).filter(|song| song.is_object()) else { return Ok(empty()) };
                let track = song_track(song, url)?;
                log!("info", "Netease", "Resolved track: {} by {}", named(song, "name", "Unknown"), artists(song));
                return Ok(json!({"loadType": "track", "data": track}));
            }
            "album" => &body["songs"],
            "playlist" => &playlist["tracks"],
            _ => &body["hotSongs"],
        };
        let tracks = songs(list).map(|song| song_track(song, url)).collect::<Result<Vec<_>, _>>()?;
        if tracks.is_empty() {
            return Ok(empty());
        }
        let count = tracks.len();
        let name = match kind {
            "album" => {
                let name = named(&body, "album.name", "Unknown Album");
                log!("info", "Netease", "Resolved album: {name} with {count} tracks");
                format!("{name} — {}", named(&body, "album.artist.name", "Unknown Artist"))
            }
            "playlist" => {
                let name = named(playlist, "name", "Unknown Playlist");
                log!("info", "Netease", "Resolved playlist: {name} with {count} tracks");
                name
            }
            _ => {
                let name = named(&body, "artist.name", "Unknown Artist");
                log!("info", "Netease", "Resolved artist top tracks: {name} with {count} tracks");
                format!("{name} — Top Tracks")
            }
        };
        Ok(json!({
            "loadType": "playlist",
            "data": {"info": {"name": name, "selectedTrack": 0}, "pluginInfo": {}, "tracks": tracks}
        }))
    }

    async fn substitute(&self, app: &App, track: &TrackInfo, want: Want) -> Loaded {
        let joined = format!("{} {}", track.title, track.author);
        let query = js::trim(&joined);
        let result = app.sources.search_with_default(app, query).await;
        let tracks = found_tracks(&result);
        if tracks.is_empty() {
            return Ok(problem("No matching track found on fallback source.", "common"));
        }
        let Some(best) = matching::best(tracks, track, &matching::Options::default()) else {
            return Ok(problem("No suitable alternative found after filtering.", "common"));
        };
        let info = js::at(best, "info");
        let stream = app.sources.track_url(app, &info_of(info), want, false).await?;
        let mut result = Map::from_iter([(String::from("newTrack"), json!({"info": info}))]);
        if let Value::Object(stream) = stream {
            result.extend(stream);
        }
        Ok(Value::Object(result))
    }
}

impl Source for Netease {
    fn traits(&self) -> Traits {
        Traits {
            search_terms: &["ntsearch"],
            patterns: [&TRACK, &ALBUM, &PLAYLIST, &ARTIST].iter().map(|regex| Regex::clone(regex)).collect(),
            priority: 45,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async {
            log!("info", "Sources", "Loaded Netease Cloud Music source.");
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, _term: &'a str, kind: &'a str) -> Task<'a, Loaded> {
        async move { self.find(app, query, kind).await.or_else(|reason| Ok(problem(&reason, "fault"))) }.boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            self.route(app, url).await.or_else(|reason| {
                log!("error", "Netease", "Exception during resolve: {reason}");
                Ok(problem(&reason, "fault"))
            })
        }
        .boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let call = Call::get(request.url).http1();
            Ok(streams::fetch(app, call, streams::any).await?.typed("mp3"))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, want: Want) -> Task<'a, Loaded> {
        async move {
            let id = &track.identifier;
            if !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()) {
                log!("info", "Netease", "Returning stream URL for id {id}");
                return Ok(json!({"url": format!("{STREAM_URL}{id}.mp3"), "protocol": "https"}));
            }
            self.substitute(app, track, want).await.or_else(|reason| Ok(problem(&reason, "fault")))
        }
        .boxed()
    }
}
