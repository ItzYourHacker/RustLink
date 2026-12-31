use aes::cipher::block_padding::NoPadding;
use aes::cipher::{BlockDecryptMut, KeyIvInit};
use futures_util::FutureExt;
use futures_util::future::join_all;
use lazy_regex::{Lazy, Regex, lazy_regex};
use serde_json::{Map, Value, json};
use url::form_urlencoded::Serializer;

use super::{
    Audio, Loaded, Source, Task, Traits, Want, empty, exception, found_tracks, info_of, lenient_base64, track_of,
};
use crate::app::App;
use crate::hls::{self, Hls, Playlist};
use crate::js;
use crate::log;
use crate::matching;
use crate::net::{Call, Payload, Proxy};
use crate::streams::{self, AudioStream, StreamRequest};
use crate::track::{self, TrackInfo};

static LINK: Lazy<Regex> = lazy_regex!(
    r"^@?(?:https?://)?(?:www\.)?gaana\.com/(?P<type>song|album|playlist|artist)/(?P<seokey>[A-Za-z0-9_-]+)(?:[?#].*)?$"
);
const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
const API: &str = "https://gaana.com/apiv2";
const STREAMS: &str = "https://gaana.com/api/stream-url";
const KEY: &[u8; 16] = b"gy1t#b@jl(b$wtme";
const HOST: &str = "https://vodhlsgaana-ebw.akamaized.net/";

pub struct Gaana {
    quality: String,
    playlist_limit: Option<f64>,
    album_limit: Option<f64>,
    artist_limit: Option<f64>,
    proxy: Option<Proxy>,
}

fn filled(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

fn records(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten().filter(|item| item.is_object())
}

fn names(value: &Value) -> String {
    records(value).filter_map(|item| filled(&item["name"])).collect::<Vec<_>>().join(", ")
}

struct Listed<'a> {
    identifier: &'a str,
    author: String,
    length: f64,
    title: &'a str,
    uri: String,
    artwork: Option<&'a str>,
    isrc: Option<&'a str>,
}

fn listed(item: Listed<'_>, plugin: Value) -> Loaded {
    let info = json!({
        "identifier": item.identifier,
        "isSeekable": true,
        "author": item.author,
        "length": track::number(item.length),
        "isStream": false,
        "position": 0,
        "title": item.title,
        "uri": item.uri,
        "artworkUrl": item.artwork,
        "isrc": item.isrc,
        "sourceName": "gaana"
    });
    track_of(info, plugin)
}

fn song_of(track: &Value) -> Result<Option<Value>, String> {
    let Some(title) = filled(&track["track_title"]).or_else(|| filled(&track["name"])) else { return Ok(None) };
    let artist = &track["artist"];
    let author =
        if artist.is_array() { names(artist) } else { filled(&artist["name"]).unwrap_or("Unknown Artist").to_owned() };
    let Some(identifier) = filled(&track["track_id"]).or_else(|| filled(&track["seokey"])) else {
        return Ok(None);
    };
    let seokey = filled(&track["seokey"]);
    let album = filled(&track["albumseokey"]).map(|key| format!("https://gaana.com/album/{key}"));
    let plugin = json!({
        "trackId": filled(&track["track_id"]),
        "albumName": filled(&track["album_title"]),
        "albumUrl": album
    });
    let item = Listed {
        identifier,
        author,
        length: track["duration"].as_f64().unwrap_or_default() * 1000.0,
        title,
        uri: seokey.map_or_else(String::new, |key| format!("https://gaana.com/song/{key}")),
        artwork: filled(&track["artwork_large"]).or_else(|| filled(&track["atw"])),
        isrc: filled(&track["isrc"]),
    };
    listed(item, plugin).map(Some)
}

fn entity_of(entity: &Value) -> Result<Option<Value>, String> {
    let value = |key: &str| {
        let mut entries = records(&entity["entity_info"]);
        entries.find(|entry| entry["key"] == key).map_or(&Value::Null, |entry| &entry["value"])
    };
    let (title, identifier, seokey) =
        (filled(&entity["name"]), filled(&entity["entity_id"]), filled(&entity["seokey"]));
    let (Some(title), Some(identifier), Some(seokey)) = (title, identifier, seokey) else { return Ok(None) };
    let item = Listed {
        identifier,
        author: names(value("artist")),
        length: value("duration").as_f64().unwrap_or_default() * 1000.0,
        title,
        uri: format!("https://gaana.com/song/{seokey}"),
        artwork: filled(&entity["atw"]),
        isrc: filled(value("isrc")),
    };
    listed(item, json!({})).map(Some)
}

fn collected(item: &Value, kind: &str) -> Loaded {
    let seokey = filled(&item["seo"]).unwrap_or_default();
    let entry = Listed {
        identifier: seokey,
        author: filled(&item["sti"]).unwrap_or("Gaana").to_owned(),
        length: 0.0,
        title: filled(&item["ti"]).or_else(|| filled(&item["name"])).unwrap_or("Unknown"),
        uri: format!("https://gaana.com/{kind}/{seokey}"),
        artwork: filled(&item["aw"]).or_else(|| filled(&item["atw"])),
        isrc: None,
    };
    listed(entry, json!({"type": kind}))
}

fn headers(call: Call, path: &str) -> Call {
    call.header("User-Agent", AGENT)
        .header("Accept", "application/json, text/plain, */*")
        .header("Origin", "https://gaana.com")
        .header("Referer", format!("https://gaana.com/{path}"))
        .http1()
}

fn decrypt(encrypted: &str) -> Option<String> {
    let offset = encrypted.chars().next()?.to_digit(10)? as usize;
    let iv: [u8; 16] = encrypted.get(offset..offset + 16)?.as_bytes().try_into().ok()?;
    let mut data = lenient_base64(&format!("{}==", encrypted.get(offset + 16..)?));
    let decipher = cbc::Decryptor::<aes::Aes128>::new(KEY.into(), &iv.into());
    let plain = decipher.decrypt_padded_mut::<NoPadding>(&mut data).ok()?;
    let text = String::from_utf8_lossy(plain).replace('\0', "");
    let text: String = js::trim(&text).chars().filter(|c| (' '..='~').contains(c)).collect();
    let start = text.contains("/hls/").then(|| text.find("hls/")).flatten()?;
    Some(format!("{HOST}{}", &text[start..]))
}

fn complete(info: &Value) -> bool {
    ["identifier", "author", "title", "uri", "sourceName"].iter().all(|key| info[*key].is_string())
        && ["isSeekable", "isStream"].iter().all(|key| info[*key].is_boolean())
        && ["length", "position"].iter().all(|key| info[*key].is_number())
}

impl Gaana {
    pub fn new(config: &Value) -> Self {
        let proxy = js::at(config, "network.proxy");
        let text = |name: &str| proxy[name].as_str().unwrap_or_default().to_owned();
        Self {
            quality: filled(&config["streamQuality"]).unwrap_or("high").to_owned(),
            playlist_limit: config["playlistLoadLimit"].as_f64(),
            album_limit: config["albumLoadLimit"].as_f64(),
            artist_limit: config["artistLoadLimit"].as_f64(),
            proxy: filled(&proxy["url"]).map(|url| Proxy {
                url: url.to_owned(),
                kind: None,
                username: text("username"),
                password: text("password"),
            }),
        }
    }

    async fn api(&self, app: &App, params: &[(&str, &str)], path: &str) -> Result<Value, String> {
        let call = headers(Call::new(http::Method::POST, address(params)), path).plain().via(self.proxy.clone());
        let reply = app.net.request(&call).await?;
        if reply.failed() || !js::truthy(&reply.body) {
            return Ok(Value::Null);
        }
        Ok(match reply.body.as_str() {
            Some(text) => serde_json::from_str(text).unwrap_or_default(),
            None => reply.body,
        })
    }

    async fn song(&self, app: &App, seokey: &str) -> Loaded {
        let params = [("type", "songDetail"), ("seokey", seokey)];
        let data = self.api(app, &params, &format!("song/{seokey}")).await?;
        let first = records(&data["tracks"]).next();
        Ok(match first.map(song_of).transpose()?.flatten() {
            Some(track) => json!({"loadType": "track", "data": track}),
            None => empty(),
        })
    }

    fn limit(&self, app: &App, kind: &str) -> usize {
        let fallback = app.setting("playback.maxPlaylistLength").as_f64().unwrap_or(100.0);
        let own = match kind {
            "album" => self.album_limit,
            "artist" => self.artist_limit,
            _ => self.playlist_limit,
        };
        own.unwrap_or(fallback).max(0.0) as usize
    }

    #[allow(clippy::too_many_arguments)]
    fn playlist(
        &self,
        app: &App,
        name: &str,
        items: &[&Value],
        kind: &str,
        seokey: &str,
        artwork: Option<&str>,
        author: Option<&str>,
    ) -> Loaded {
        let mut tracks = Vec::new();
        for item in items {
            let track = if js::truthy(&item["track_id"]) || js::truthy(&item["track_title"]) {
                song_of(item)?
            } else {
                entity_of(item)?
            };
            tracks.extend(track);
        }
        tracks.truncate(self.limit(app, kind));
        let name = if kind == "artist" { format!("{name}'s Top Tracks") } else { name.to_owned() };
        let mut plugin = Map::new();
        plugin.insert(String::from("type"), kind.into());
        plugin.insert(String::from("url"), format!("https://gaana.com/{kind}/{seokey}").into());
        plugin.insert(String::from("artwork"), artwork.into());
        if let Some(author) = author {
            plugin.insert(String::from("author"), author.into());
        }
        Ok(json!({
            "loadType": "playlist",
            "data": {"info": {"name": name, "selectedTrack": 0}, "pluginInfo": plugin, "tracks": tracks}
        }))
    }

    async fn collection(&self, app: &App, kind: &str, seokey: &str) -> Loaded {
        let method = format!("{kind}Detail");
        let params = [("type", method.as_str()), ("seokey", seokey)];
        let path = format!("{kind}/{seokey}");
        let data = self.api(app, &params, &path).await?;
        if kind != "artist" {
            let items: Vec<&Value> = records(&data["tracks"]).collect();
            if items.is_empty() {
                return Ok(empty());
            }
            let head = &data[kind];
            let fallback = if kind == "album" { "Unknown Album" } else { "Unknown Playlist" };
            let name = filled(&head["title"]).unwrap_or(fallback);
            let author = records(&head["artist"]).next().and_then(|artist| filled(&artist["name"]));
            let author = author.filter(|_| kind == "album");
            return self.playlist(app, name, &items, kind, seokey, filled(&head["atw"]), author);
        }
        let Some(artist) = records(&data["artist"]).next() else { return Ok(empty()) };
        let Some(id) = filled(&artist["artist_id"]) else { return Ok(empty()) };
        let params = [
            ("type", "artistTrackList"),
            ("id", id),
            ("language", ""),
            ("order", "0"),
            ("page", "0"),
            ("sortBy", "popularity"),
        ];
        let data = self.api(app, &params, &path).await?;
        let mut items: Vec<&Value> = records(&data["tracks"]).collect();
        if items.is_empty() {
            items = records(&data["entities"]).collect();
        }
        if items.is_empty() {
            return Ok(empty());
        }
        let name = filled(&artist["name"]).unwrap_or("Unknown Artist");
        self.playlist(app, name, &items, kind, seokey, filled(&artist["artwork_bio"]), None)
    }

    async fn find(&self, app: &App, query: &str, kind: &str) -> Loaded {
        let mut params = vec![("country", "IN"), ("page", "0"), ("type", "search"), ("keyword", query)];
        if matches!(kind, "track" | "album" | "artist" | "playlist") {
            params.push(("secType", kind));
        }
        let path = format!("search/{}", js::encode_uri_component(query));
        let data = self.api(app, &params, &path).await?;
        let mut letters = kind.chars();
        let wanted = letters.next().map(|first| format!("{}{}", first.to_uppercase(), letters.as_str()));
        let group = records(&data["gr"]).find(|group| group["ty"].as_str() == wanted.as_deref());
        let Some(group) = group else { return Ok(empty()) };
        let limit = app.setting("search.maxResults").as_f64().unwrap_or(10.0).max(0.0) as usize;
        let items: Vec<&Value> = records(&group["gd"]).take(limit).collect();
        if items.is_empty() {
            return Ok(empty());
        }
        let results = if kind == "track" {
            let keys = items.iter().filter_map(|item| filled(&item["seo"]).or_else(|| filled(&item["id"])));
            let loaded = join_all(keys.map(|key| self.song(app, key))).await;
            let mut tracks = Vec::new();
            for result in loaded {
                let result = result?;
                if result["loadType"] == "track" {
                    tracks.push(result["data"].clone());
                }
            }
            tracks
        } else {
            items.iter().map(|item| collected(item, kind)).collect::<Result<_, _>>()?
        };
        Ok(if results.is_empty() { empty() } else { json!({"loadType": "search", "data": results}) })
    }

    async fn segments(&self, app: &App, url: &str) -> Result<Vec<Value>, String> {
        let fetch = |url: String| async move {
            let call = headers(Call::get(url), "").via(self.proxy.clone());
            app.net.request(&call).await
        };
        let reply = fetch(url.to_owned()).await?;
        let body = reply.body.as_str().ok_or("Empty manifest")?;
        match hls::parse(body, url)? {
            Playlist::Media(media) => Ok(media.segments),
            Playlist::Master { variants, .. } => {
                let best = variants.into_iter().next().ok_or("No HLS variants available")?;
                let reply = fetch(best.url.clone()).await?;
                let body = reply.body.as_str().ok_or("Variant manifest is empty")?;
                match hls::parse(body, &best.url)? {
                    Playlist::Media(media) => Ok(media.segments),
                    Playlist::Master { .. } => Err(String::from("Nested master playlist not supported")),
                }
            }
        }
    }

    async fn direct(&self, app: &App, id: &str) -> Result<Option<Value>, String> {
        let form = Serializer::new(String::new())
            .append_pair("quality", &self.quality)
            .append_pair("track_id", id)
            .append_pair("stream_format", "mp4")
            .finish();
        let mut call = headers(Call::new(http::Method::POST, STREAMS), "")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .via(self.proxy.clone());
        call.payload = Payload::Text(form);
        let reply = app.net.request(&call).await?;
        let path = filled(&reply.body["data"]["stream_path"]);
        let Some(path) = path.filter(|_| !reply.failed() && reply.body["api_status"] == "success") else {
            return Ok(None);
        };
        let Some(url) = decrypt(path) else { return Ok(None) };
        let segments = match self.segments(app, &url).await {
            Ok(segments) => segments,
            Err(reason) => {
                log!("debug", "Gaana", "Manifest parsing failed: {reason}. Using HLS protocol as fallback.");
                return Ok(Some(json!({"url": url, "protocol": "hls", "format": "mpegts"})));
            }
        };
        let Some(first) = segments.first() else { return Ok(None) };
        let target = first["url"].as_str().unwrap_or_default();
        let format = [(".m4s", "fmp4"), (".mp4", "mp4"), (".ts", "mpegts"), (".aac", "aac")]
            .iter()
            .find(|(ending, _)| target.contains(ending))
            .map_or("mp4", |(_, format)| format);
        let mut extra = Map::new();
        if let Some(initial) = first["map"].get("uri") {
            extra.insert(String::from("initUrl"), initial.clone());
        }
        extra.insert(String::from("segments"), segments.into());
        extra.insert(String::from("format"), format.into());
        let shown = if format == "mpegts" { "mpegts" } else { "mp4" };
        Ok(Some(json!({"url": url, "protocol": "hls", "format": shown, "additionalData": extra})))
    }

    async fn stream(&self, app: &App, track: &TrackInfo) -> Loaded {
        let id = &track.identifier;
        if !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()) {
            match self.direct(app, id).await {
                Ok(Some(result)) => return Ok(result),
                Ok(None) => {}
                Err(reason) => {
                    log!("debug", "Gaana", "Direct stream fetch failed for {}: {reason}", track.title)
                }
            }
        }
        log!("warn", "Gaana", "Direct playback for {} failed. Falling back to default search matching.", track.title);
        let found = app.sources.search_with_default(app, &format!("{} {}", track.title, track.author)).await;
        let tracks: Vec<&Value> =
            found_tracks(&found).iter().map(|item| &item["info"]).filter(|info| complete(info)).collect();
        let candidates: Vec<Value> = tracks
            .iter()
            .map(|info| {
                json!({"info": {
                    "title": info["title"],
                    "author": info["author"],
                    "length": info["length"],
                    "uri": info["uri"]
                }})
            })
            .collect();
        let missing = || exception("No suitable alternative found in default search.", "fault");
        let Some(best) = matching::best(&candidates, track, &matching::Options::default()) else {
            return Ok(missing());
        };
        let same = |info: &&&Value| ["title", "author", "length"].iter().all(|key| info[*key] == best["info"][*key]);
        let Some(chosen) = tracks.iter().find(same) else { return Ok(missing()) };
        let mut info = Map::new();
        for key in ["identifier", "isSeekable", "author", "length", "isStream", "position", "title", "uri"] {
            info.insert(key.to_owned(), chosen[key].clone());
        }
        info.insert(String::from("artworkUrl"), filled(&chosen["artworkUrl"]).into());
        info.insert(String::from("isrc"), filled(&chosen["isrc"]).into());
        info.insert(String::from("sourceName"), chosen["sourceName"].clone());
        let info = Value::Object(info);
        let stream = app.sources.track_url(app, &info_of(&info), Want::default(), false).await?;
        let mut result = Map::from_iter([(String::from("newTrack"), json!({"info": info}))]);
        if let Value::Object(stream) = stream {
            result.extend(stream);
        }
        Ok(result.into())
    }
}

fn address(params: &[(&str, &str)]) -> String {
    let mut query = Serializer::new(String::new());
    query.extend_pairs(params);
    format!("{API}?{}", query.finish())
}

impl Source for Gaana {
    fn traits(&self) -> Traits {
        Traits {
            search_terms: &["gnsearch", "gaanasearch"],
            patterns: vec![Regex::clone(&LINK)],
            priority: 70,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async { true }.boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, _term: &'a str, kind: &'a str) -> Task<'a, Loaded> {
        async move {
            self.find(app, query, kind).await.or_else(|reason| {
                Ok(json!({"loadType": "error", "exception": {"message": reason, "severity": "fault"}}))
            })
        }
        .boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            let Some(found) = LINK.captures(url) else { return Ok(empty()) };
            let group = |name: &str| found.name(name).map(|found| found.as_str()).unwrap_or_default();
            match group("type") {
                "song" => self.song(app, group("seokey")).await,
                kind => self.collection(app, kind, group("seokey")).await,
            }
        }
        .boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let kind_of = |format: &str| match format {
                "ts" | "mpegts" => "mpegts",
                "aac" => "aac",
                _ => "mp4",
            };
            let call = |url: &str| headers(Call::get(url), "").via(self.proxy.clone());
            if request.protocol == "hls" {
                let hls = Hls {
                    url: request.url.to_owned(),
                    headers: call(request.url).headers,
                    proxy: self.proxy.clone(),
                    start: request.start,
                    ..Hls::default()
                };
                return Ok(AudioStream::new(hls::open(app, hls), Some(String::from("mpegts"))));
            }
            let segments = js::at(request.data, "segments").as_array().map(Vec::as_slice).unwrap_or_default();
            if segments.is_empty() {
                let refusal = |status| (status != 200).then(|| format!("Stream status {status}: request failed"));
                let format = [".ts", ".aac"].iter().find(|format| request.url.contains(**format));
                let kind = kind_of(format.map_or("mp4", |format| &format[1..]));
                return Ok(streams::fetch(app, call(request.url), refusal).await?.typed(kind));
            }
            let (mut starts, mut elapsed) = (0.0, 0.0);
            let first = segments.iter().position(|segment| {
                starts = elapsed;
                elapsed += js::at(segment, "duration").as_f64().unwrap_or_default() * 1000.0;
                elapsed > request.start
            });
            let init = filled(js::at(request.data, "initUrl")).into_iter();
            let urls =
                segments[first.unwrap_or_default()..].iter().filter_map(|segment| filled(js::at(segment, "url")));
            let calls = init.chain(urls).map(call).collect();
            let kind = kind_of(js::at(request.data, "format").as_str().unwrap_or("mp4"));
            let starts = first.map_or(0.0, |_| starts);
            Ok(AudioStream::new(streams::chain(app, None, calls, true), Some(kind.to_owned())).starting_at(starts))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move { self.stream(app, track).await }.boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockEncryptMut;

    #[test]
    fn stream_paths_are_decrypted() {
        let iv = b"0123456789abcdef";
        let mut plain = b"x/y/hls/a/b.m3u8".to_vec();
        plain.resize(32, 0);
        let length = plain.len();
        let cipher = cbc::Encryptor::<aes::Aes128>::new(KEY.into(), iv.into());
        let sealed = cipher.encrypt_padded_mut::<NoPadding>(&mut plain, length).map(<[u8]>::to_vec);
        let encoded =
            sealed.map(|sealed| base64::Engine::encode(&base64::engine::general_purpose::STANDARD_NO_PAD, sealed));
        let message = format!("2z0123456789abcdef{}", encoded.unwrap_or_default());
        assert_eq!(decrypt(&message), Some(format!("{HOST}hls/a/b.m3u8")));
        assert_eq!(decrypt("zzz"), None);
    }
}
