use futures_util::FutureExt;
use indexmap::IndexMap;
use lazy_regex::{Lazy, Regex, lazy_regex};
use rand::Rng;
use serde_json::{Map, Value, json};

use super::{Loaded, Source, Task, Traits, Want, empty, exception, found_tracks, info_of, lenient_base64, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::matching;
use crate::net::{Call, Reply};
use crate::track::{self, TrackInfo};

static LINK: Lazy<Regex> =
    lazy_regex!(r"^https?://(?:play\.|www\.)?anghami\.com/(?:song|album|playlist|artist)/([0-9]+)");
const AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/91.0.4472.124 Safari/537.36";
const GATEWAY: &str = "https://api.anghami.com/gateway.php";

pub struct Anghami {
    device: String,
    cookies: String,
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn number(&mut self) -> Result<u32, String> {
        let mut value = 0_u32;
        let mut shift = 0;
        while let Some(byte) = self.bytes.get(self.at) {
            self.at += 1;
            value |= u32::from(byte & 127).wrapping_shl(shift);
            if *byte < 128 {
                break;
            }
            shift += 7;
            if shift >= 35 {
                return Err(String::from("Varint too long"));
            }
        }
        Ok(value)
    }

    fn take(&mut self) -> Result<&'a [u8], String> {
        let length = self.number()? as usize;
        let start = self.at.min(self.bytes.len());
        self.at = self.at.saturating_add(length);
        Ok(&self.bytes[start..self.at.min(self.bytes.len())])
    }

    fn text(&mut self) -> Result<String, String> {
        Ok(String::from_utf8_lossy(self.take()?).into_owned())
    }

    fn float(&mut self) -> Result<f64, String> {
        let found = self.bytes.get(self.at..).and_then(|rest| rest.first_chunk::<4>());
        let found = found.ok_or("Attempt to access memory outside buffer bounds")?;
        self.at += 4;
        Ok(f64::from(f32::from_le_bytes(*found)))
    }

    fn skip(&mut self, wire: u32) -> Result<(), String> {
        match wire {
            0 => {
                self.number()?;
            }
            1 => self.at += 8,
            2 => {
                self.take()?;
            }
            5 => self.at += 4,
            other => return Err(format!("Unknown wire type: {other}")),
        }
        Ok(())
    }

    fn field(&mut self) -> Result<Option<(u32, u32)>, String> {
        if self.at >= self.bytes.len() {
            return Ok(None);
        }
        let tag = self.number()?;
        Ok(Some((tag >> 3, tag & 7)))
    }
}

fn song_message(bytes: &[u8]) -> Result<Value, String> {
    let mut reader = Reader { bytes, at: 0 };
    let mut song = Map::new();
    for name in ["id", "title", "artist", "coverArt"] {
        song.insert(name.to_owned(), "".into());
    }
    song.insert(String::from("duration"), 0.into());
    while let Some((field, wire)) = reader.field()? {
        let name = match field {
            1 => "id",
            2 => "title",
            5 => "artist",
            10 => "coverArt",
            9 => {
                song.insert(String::from("duration"), track::number(reader.float()?));
                continue;
            }
            _ => {
                reader.skip(wire)?;
                continue;
            }
        };
        song.insert(name.to_owned(), reader.text()?.into());
    }
    Ok(song.into())
}

fn batch(bytes: &[u8]) -> Result<IndexMap<String, Value>, String> {
    let mut reader = Reader { bytes, at: 0 };
    let mut songs = IndexMap::new();
    while let Some((field, wire)) = reader.field()? {
        if field != 2 {
            reader.skip(wire)?;
            continue;
        }
        let mut entry = Reader { bytes: reader.take()?, at: 0 };
        let mut key = String::new();
        let mut song = None;
        while let Some((field, wire)) = entry.field()? {
            match field {
                1 => key = entry.text()?,
                2 => song = Some(song_message(entry.take()?)?),
                _ => entry.skip(wire)?,
            }
        }
        if let Some(song) = song.filter(|_| !key.is_empty()) {
            songs.insert(key, song);
        }
    }
    Ok(songs)
}

fn key_order(key: &str) -> u64 {
    key.parse::<u32>().ok().filter(|number| number.to_string() == key).map_or(u64::MAX, u64::from)
}

fn text(value: &Value) -> Option<String> {
    match value {
        Value::String(_) | Value::Number(_) => Some(js::to_text(value)),
        _ => None,
    }
}

fn record(value: &Value) -> Option<&Value> {
    value.is_object().then_some(value)
}

fn build(item: &Value) -> Result<Option<Value>, String> {
    let Some(id) = text(&item["id"]).filter(|id| !id.is_empty()) else { return Ok(None) };
    let first = |names: &[&str]| names.iter().find_map(|name| text(&item[*name]));
    let artwork = first(&["coverArt", "AlbumArt", "cover"]).filter(|art| !art.is_empty());
    let seconds = text(&item["duration"]).and_then(|text| js::parse_float(&text));
    let length = seconds.filter(|seconds| seconds.is_finite()).map_or(0.0, |seconds| js::round(seconds * 1000.0));
    let info = json!({
        "identifier": id,
        "isSeekable": true,
        "author": first(&["artist", "artistName"]).unwrap_or_else(|| String::from("Unknown Artist")),
        "length": track::number(length),
        "isStream": false,
        "position": 0,
        "title": first(&["title", "name"]).unwrap_or_else(|| String::from("Unknown Title")),
        "uri": format!("https://play.anghami.com/song/{id}"),
        "artworkUrl": artwork.map(|art| format!("https://artwork.anghcdn.co/?id={art}&size=640")),
        "isrc": null,
        "sourceName": "anghami"
    });
    track_of(info, json!({})).map(Some)
}

fn build_all<'a>(items: impl IntoIterator<Item = &'a Value>) -> Result<Vec<Value>, String> {
    items.into_iter().filter_map(|item| build(item).transpose()).collect()
}

fn meta_of(body: &Value) -> (&Value, &Value) {
    let meta = record(&body["playlist"]).or_else(|| record(&body["album"])).unwrap_or(&Value::Null);
    let attributes = record(&meta["_attributes"]).or_else(|| record(&body["_attributes"])).unwrap_or(&Value::Null);
    (meta, attributes)
}

fn section(body: &Value, wanted: impl Fn(&Value) -> bool) -> impl Iterator<Item = &Value> {
    let found = body["sections"].as_array().into_iter().flatten().find(|section| wanted(section));
    found.and_then(|section| section["data"].as_array()).into_iter().flatten()
}

fn buffered(body: &Value) -> Result<Vec<Value>, String> {
    let Some(buffers) = body["songbuffers"].as_array() else { return Ok(Vec::new()) };
    let mut songs = IndexMap::new();
    for buffer in buffers.iter().filter_map(Value::as_str) {
        match batch(&lenient_base64(buffer)) {
            Ok(mut decoded) => {
                decoded.sort_by_cached_key(|key, _| key_order(key));
                songs.extend(decoded);
            }
            Err(reason) => log!("error", "Anghami", "Failed to decode playlist buffer: {reason}"),
        }
    }
    let (_, attributes) = meta_of(body);
    let order = text(&body["songorder"]).or_else(|| text(&attributes["songorder"]));
    match order.filter(|order| !order.is_empty()) {
        Some(order) => build_all(order.split(',').filter_map(|id| songs.get(js::trim(id)))),
        None => build_all(songs.values()),
    }
}

fn mapped(body: &Value) -> Result<Vec<Value>, String> {
    let (meta, attributes) = meta_of(body);
    let listed = record(&body["playlist"]["songs"])
        .or_else(|| record(&body["songs"]))
        .or_else(|| record(&body["album"]["songs"]))
        .and_then(Value::as_object);
    let Some(listed) = listed else { return Ok(Vec::new()) };
    let mut entries: Vec<(&String, &Value)> = listed.iter().collect();
    entries.sort_by_cached_key(|(key, _)| key_order(key));
    let mut songs = IndexMap::new();
    for (_, entry) in entries {
        let Some(entry) = record(entry) else { continue };
        let song = record(&entry["_attributes"]).unwrap_or(entry);
        if let Some(id) = text(&song["id"]).filter(|id| !id.is_empty()) {
            songs.insert(id, song);
        }
    }
    let order = [&meta["songorder"], &attributes["songorder"], &body["songorder"]].into_iter().find_map(text);
    let mut tracks = match order.filter(|order| !order.is_empty()) {
        Some(order) => build_all(order.split(',').filter_map(|id| songs.get(js::trim(id)).copied()))?,
        None => Vec::new(),
    };
    if tracks.is_empty() {
        tracks = build_all(songs.values().copied())?;
    }
    Ok(tracks)
}

fn collection_tracks(body: &Value) -> Result<Vec<Value>, String> {
    let tracks = buffered(body)?;
    if !tracks.is_empty() {
        return Ok(tracks);
    }
    let tracks = build_all(section(body, |section| {
        section["type"] == "song" || section["group"] == "songs" || section["group"] == "album_songs"
    }))?;
    if !tracks.is_empty() {
        return Ok(tracks);
    }
    let tracks = mapped(body)?;
    if !tracks.is_empty() {
        return Ok(tracks);
    }
    build_all(body["data"].as_array().into_iter().flatten())
}

fn playlist(name: String, tracks: Vec<Value>) -> Value {
    let data = json!({"info": {"name": name, "selectedTrack": 0}, "pluginInfo": {}, "tracks": tracks});
    json!({"loadType": "playlist", "data": data})
}

fn search_url(query: &str) -> String {
    format!("{GATEWAY}?type=GETtabsearch&query={query}&web2=true&language=en&output=json")
}

impl Anghami {
    pub fn new(config: &Value) -> Self {
        let cookies = config["cookies"].as_str().unwrap_or_default().to_owned();
        let mut device: String =
            (0..32).map(|_| char::from_digit(rand::rng().random_range(0..16), 16).unwrap_or('0')).collect();
        let fingerprint = cookies
            .split(';')
            .filter_map(|cookie| js::trim(cookie).split_once('='))
            .find(|(name, value)| *name == "fingerprint" && !value.is_empty());
        if let Some((_, value)) = fingerprint {
            match serde_json::from_slice::<Value>(&lenient_base64(value)) {
                Ok(found) => {
                    if let Some(found) = found["fp"].as_str().filter(|found| !found.is_empty()) {
                        device = found.to_owned();
                        log!("info", "Anghami", "Extracted UDID from config cookies: {device}");
                    }
                }
                Err(reason) => log!("warn", "Anghami", "Failed to decode fingerprint cookie: {reason}"),
            }
        }
        Self { device, cookies }
    }

    async fn get(&self, app: &App, url: &str) -> Result<Reply, String> {
        let mut call = Call::get(url)
            .header("User-Agent", AGENT)
            .header("X-ANGH-UDID", self.device.as_str())
            .header("X-ANGH-TS", (js::now_ms() / 1000).to_string())
            .header("Referer", "https://play.anghami.com/")
            .header("Origin", "https://play.anghami.com");
        if !self.cookies.is_empty() {
            call = call.header("Cookie", self.cookies.as_str());
        }
        app.net.request(&call).await
    }

    async fn find(&self, app: &App, query: &str) -> Loaded {
        log!("debug", "Sources", "Searching Anghami for: \"{query}\"");
        let reply = self.get(app, &search_url(&js::encode_uri_component(query))).await?;
        if let Some(reason) = reply.error {
            let exception = json!({"message": reason, "severity": "common"});
            return Ok(json!({"loadType": "error", "exception": exception}));
        }
        let tracks =
            build_all(section(&reply.body, |section| section["type"] == "genericitem" && section["group"] == "songs"))?;
        Ok(if tracks.is_empty() { empty() } else { json!({"loadType": "search", "data": tracks}) })
    }

    async fn song(&self, app: &App, id: &str) -> Loaded {
        let url = format!("{GATEWAY}?type=GETsongdata&songId={id}&output=jsonhp");
        let reply = self.get(app, &url).await?;
        if reply.error.is_some() || reply.body["status"] != "ok" {
            let found = self.get(app, &search_url(id)).await?;
            for section in found.body["sections"].as_array().into_iter().flatten() {
                let items = section["data"].as_array().into_iter().flatten();
                let matched = items.into_iter().find(|item| {
                    let held = if item["id"].is_null() { String::new() } else { js::to_text(&item["id"]) };
                    held == id
                });
                if let Some(matched) = matched {
                    if let Some(track) = build(matched)? {
                        return Ok(json!({"loadType": "track", "data": track}));
                    }
                    break;
                }
            }
            let message = reply.error.unwrap_or_else(|| String::from("Failed to resolve song"));
            return Ok(json!({"loadType": "error", "exception": {"message": message, "severity": "common"}}));
        }
        Ok(match build(&reply.body)? {
            Some(track) => json!({"loadType": "track", "data": track}),
            None => empty(),
        })
    }

    async fn collection(&self, app: &App, id: &str, kind: &str) -> Loaded {
        let method = if kind == "album" { "GETalbumdata" } else { "GETplaylistdata" };
        for extra in ["", "&buffered=1"] {
            let url = format!("{GATEWAY}?type={method}&{kind}Id={id}&web2=true&language=en&output=json{extra}");
            let reply = self.get(app, &url).await?;
            let body = &reply.body;
            if reply.error.is_some() || !body.is_object() || js::truthy(&body["error"]) {
                continue;
            }
            let tracks = collection_tracks(body)?;
            if tracks.is_empty() {
                continue;
            }
            let (meta, attributes) = meta_of(body);
            let name = [
                &body["title"],
                &body["name"],
                &meta["title"],
                &meta["name"],
                &attributes["title"],
                &attributes["name"],
            ]
            .into_iter()
            .find_map(text);
            return Ok(playlist(name.unwrap_or_else(|| String::from("Unknown Playlist")), tracks));
        }
        Ok(empty())
    }

    async fn artist(&self, app: &App, id: &str) -> Loaded {
        let url = format!("{GATEWAY}?type=GETartistprofile&artistId={id}&web2=true&language=en&output=json");
        let reply = self.get(app, &url).await?;
        let body = &reply.body;
        if reply.error.is_some() || !body.is_object() {
            return Ok(empty());
        }
        let tracks = if body["sections"].is_array() {
            build_all(section(body, |section| section["group"] == "songs" || section["type"] == "song"))?
        } else {
            build_all(body["data"].as_array().into_iter().flatten())?
        };
        if tracks.is_empty() {
            return Ok(empty());
        }
        let name = text(&body["name"]).or_else(|| text(&body["title"]));
        Ok(playlist(name.unwrap_or_else(|| String::from("Artist Top Tracks")), tracks))
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        let Some(id) = LINK.captures(url).and_then(|found| found.get(1)) else { return Ok(empty()) };
        let id = id.as_str();
        let Some(kind) =
            ["song", "album", "playlist", "artist"].into_iter().find(|kind| url.contains(&format!("/{kind}/")))
        else {
            return Ok(empty());
        };
        log!("debug", "Sources", "Resolving Anghami URL: {url} (Type: {kind}, ID: {id})");
        match kind {
            "song" => self.song(app, id).await,
            "artist" => self.artist(app, id).await,
            kind => self.collection(app, id, kind).await,
        }
    }

    async fn stream(&self, app: &App, track: &TrackInfo) -> Loaded {
        let query = format!("{} - {}", track.title, track.author);
        let found = app.sources.search_with_default(app, &query).await;
        let tracks = found_tracks(&found);
        if tracks.is_empty() {
            return Ok(exception("No suitable alternative found via default search.", "common"));
        }
        let Some(best) = matching::best(tracks, track, &matching::Options::default()) else {
            return Ok(exception("No suitable alternative found after filtering.", "common"));
        };
        let stream = app.sources.track_url(app, &info_of(&best["info"]), Want::default(), false).await?;
        let mut result = match stream {
            Value::Object(stream) => stream,
            _ => Map::new(),
        };
        result.insert(String::from("newTrack"), json!({"info": best["info"]}));
        Ok(result.into())
    }
}

impl Source for Anghami {
    fn traits(&self) -> Traits {
        Traits { search_terms: &["agsearch"], patterns: vec![Regex::clone(&LINK)], priority: 80, ..Traits::default() }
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

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move {
            self.stream(app, track).await.or_else(|reason| {
                log!("warn", "Anghami", "Search for \"{} - {}\" failed: {reason}", track.title, track.author);
                Ok(exception(&reason, "fault"))
            })
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn song_batches_are_read() -> Result<(), String> {
        let song = [vec![0x0a, 1, b'7', 0x12, 2, b'h', b'i', 0x4d], 1.5_f32.to_le_bytes().to_vec()].concat();
        let entry = [vec![0x0a, 1, b'7', 0x12, song.len() as u8], song].concat();
        let message = [vec![0x08, 1, 0x12, entry.len() as u8], entry].concat();
        let songs = batch(&message)?;
        assert_eq!(
            songs.get("7").map(|song| (song["title"].clone(), song["duration"].clone())),
            Some((json!("hi"), json!(1.5)))
        );
        assert_eq!(batch(&[0x1f]), Err(String::from("Unknown wire type: 7")));
        Ok(())
    }
}
