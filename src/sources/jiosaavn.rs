use des::Des;
use des::cipher::{BlockDecrypt, KeyInit};
use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_is_match, regex_replace_all};
use serde_json::{Value, json};
use url::form_urlencoded::Serializer;

use super::{
    Audio, Loaded, Source, Task, Traits, Want, empty, exception, found_tracks, info_of, lenient_base64, play_copy,
    track_of,
};
use crate::app::App;
use crate::js;
use crate::log;
use crate::matching;
use crate::net::{Call, Proxy};
use crate::streams::{self, StreamRequest};
use crate::track::TrackInfo;

static LINK: Lazy<Regex> = lazy_regex!(
    r"https?://(?:www\.)?jiosaavn\.com/(?:(?P<type>album|featured|song|s/playlist|artist)/)(?:[^/]+/)(?P<id>[A-Za-z0-9_,-]+)"
);
const API: &str = "https://www.jiosaavn.com/api.php";
const KEY: &[u8; 8] = b"38346591";
const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/115.0.0.0 Safari/537.36";

pub struct JioSaavn {
    playlist_limit: String,
    artist_limit: String,
    proxy: Option<Proxy>,
}

fn clean(value: &str) -> String {
    regex_replace_all!("&(?:quot|amp);", value, |tag: &str| if tag == "&amp;" { "&" } else { "\"" }).into_owned()
}

fn either<'a>(values: impl IntoIterator<Item = &'a Value>) -> Option<&'a Value> {
    values.into_iter().find(|value| js::truthy(value))
}

fn song(value: &Value) -> Option<&Value> {
    let id = value.as_object()?.get("id")?;
    (id.is_string() || id.is_number()).then_some(value)
}

fn parse(value: &Value) -> Result<Option<Value>, String> {
    let Some(json) = song(value) else { return Ok(None) };
    let at = |path: &str| js::at(json, path);
    let title = either([at("title"), at("song")]).map_or_else(|| String::from("Unknown"), js::to_text);
    let duration = either([at("more_info.duration"), at("duration")]).map_or_else(|| String::from("0"), js::to_text);
    let duration = js::parse_int(&duration).map_or(0, |seconds| seconds.saturating_mul(1000));
    let artists = [at("more_info.artistMap.primary_artists"), at("more_info.artistMap.artists")]
        .into_iter()
        .find_map(|list| list.as_array().filter(|list| !list.is_empty()));
    let author = match artists {
        Some(artists) => {
            let names = artists.iter().filter_map(|artist| js::at(artist, "name").as_str());
            names.filter(|name| !name.is_empty()).collect::<Vec<_>>().join(", ")
        }
        None => either([at("more_info.music"), at("primary_artists"), at("singers")])
            .map_or_else(|| String::from("Unknown Artist"), js::to_text),
    };
    let artwork = at("image").as_str().filter(|image| !image.is_empty());
    let info = json!({
        "identifier": js::to_text(at("id")),
        "isSeekable": true,
        "author": clean(&author),
        "length": duration,
        "isStream": false,
        "position": 0,
        "title": clean(&title),
        "uri": at("perma_url").as_str().unwrap_or_default(),
        "artworkUrl": artwork.map(|image| image.replacen("150x150", "500x500", 1)),
        "isrc": null,
        "sourceName": "jiosaavn"
    });
    track_of(info, json!({})).map(Some)
}

fn parse_all<'a>(items: impl IntoIterator<Item = &'a Value>) -> Result<Vec<Value>, String> {
    items.into_iter().filter_map(|item| parse(item).transpose()).collect()
}

fn failed(message: &str) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": "fault"}})
}

fn recommendations(tracks: Vec<Value>) -> Value {
    json!({
        "loadType": "playlist",
        "data": {
            "info": {"name": "JioSaavn Recommendations", "selectedTrack": 0},
            "pluginInfo": {"type": "recommendations"},
            "tracks": tracks
        }
    })
}

fn decrypt(encrypted: &str) -> Result<String, String> {
    if encrypted.is_empty() {
        return Ok(String::new());
    }
    let mut data = lenient_base64(encrypted);
    if !data.len().is_multiple_of(8) {
        return Err(String::from("Invalid DES block size"));
    }
    let cipher = Des::new(KEY.into());
    for block in data.chunks_mut(8) {
        cipher.decrypt_block(block.into());
    }
    let padding = data.last().copied().map(usize::from).unwrap_or_default();
    if (1..=8).contains(&padding)
        && padding <= data.len()
        && data[data.len() - padding..].iter().all(|byte| usize::from(*byte) == padding)
    {
        data.truncate(data.len() - padding);
    }
    Ok(String::from_utf8_lossy(&data).into_owned())
}

fn address(params: &[(&str, &str)]) -> String {
    let mut query = Serializer::new(String::new());
    query.append_pair("_format", "json").append_pair("_marker", "0").append_pair("cc", "in");
    let context = params.iter().find(|(name, _)| *name == "ctx").map_or("web6dot0", |(_, value)| *value);
    query.append_pair("ctx", context);
    for (name, value) in params.iter().filter(|(name, _)| *name != "ctx") {
        query.append_pair(name, value);
    }
    format!("{API}?{}", query.finish())
}

impl JioSaavn {
    pub fn new(config: &Value) -> Self {
        let limit = |name: &str, fallback: &str| {
            either([js::at(config, name)]).map_or_else(|| fallback.to_owned(), js::to_text)
        };
        let proxy = js::at(config, "network.proxy");
        let text = |name: &str| js::at(proxy, name).as_str().unwrap_or_default().to_owned();
        Self {
            playlist_limit: limit("playlistLoadLimit", "50"),
            artist_limit: limit("artistLoadLimit", "20"),
            proxy: js::at(proxy, "url").as_str().filter(|url| !url.is_empty()).map(|url| Proxy {
                url: url.to_owned(),
                kind: js::at(proxy, "type").as_str().map(str::to_owned),
                username: text("username"),
                password: text("password"),
            }),
        }
    }

    async fn api(&self, app: &App, params: &[(&str, &str)]) -> Result<Value, String> {
        let url = address(params);
        let call = Call::get(url)
            .header("User-Agent", AGENT)
            .header("Accept", "application/json")
            .http1()
            .via(self.proxy.clone());
        let reply = app.net.request(&call).await?;
        if reply.failed() {
            return Err(format!("JioSaavn API request failed: {}", reply.status));
        }
        match reply.body.as_str() {
            Some(text) => serde_json::from_str(text).map_err(|_| String::from("Failed to parse JioSaavn response")),
            None => Ok(reply.body),
        }
    }

    async fn metadata(&self, app: &App, id: &str) -> Result<Option<Value>, String> {
        let details = self.api(app, &[("__call", "song.getDetails"), ("pids", id)]).await?;
        if let Some(details) = details.as_object() {
            let found = details.get(id).and_then(song);
            if let Some(found) = found.or_else(|| details.get("songs").and_then(|songs| song(&songs[0]))) {
                return Ok(Some(found.clone()));
            }
        }
        log!("warn", "JioSaavn", "song.getDetails failed for {id}. Retrying with webapi.get...");
        let params = [("__call", "webapi.get"), ("api_version", "4"), ("token", id), ("type", "song")];
        let data = self.api(app, &params).await?;
        Ok(song(&data["songs"][0]).cloned())
    }

    async fn find(&self, app: &App, query: &str) -> Loaded {
        log!("debug", "JioSaavn", "Searching for: {query}");
        let params = [("__call", "search.getResults"), ("q", query), ("includeMetaTags", "1")];
        let data = self.api(app, &params).await?;
        let tracks = parse_all(js::at(&data, "results").as_array().into_iter().flatten())?;
        Ok(if tracks.is_empty() { empty() } else { json!({"loadType": "search", "data": tracks}) })
    }

    async fn search_songs(&self, app: &App, query: &str) -> Value {
        self.find(app, query).await.unwrap_or_else(|reason| {
            log!("error", "JioSaavn", "Search error: {reason}");
            failed(&reason)
        })
    }

    async fn station(&self, app: &App, id: &str) -> Loaded {
        let entity = js::encode_uri_component(&format!("[\"{id}\"]"));
        let params = [
            ("__call", "webradio.createEntityStation"),
            ("api_version", "4"),
            ("ctx", "android"),
            ("entity_id", entity.as_str()),
            ("entity_type", "queue"),
        ];
        let station = self.api(app, &params).await?;
        let station = js::at(&station, "stationid");
        if js::truthy(station) {
            let station = js::encode_uri_component(&js::to_text(station));
            let params = [
                ("__call", "webradio.getSong"),
                ("api_version", "4"),
                ("ctx", "android"),
                ("stationid", station.as_str()),
                ("k", "20"),
            ];
            let songs = self.api(app, &params).await?;
            if let Some(songs) = songs.as_object().filter(|songs| !songs.get("error").is_some_and(js::truthy)) {
                let tracks = parse_all(songs.values().map(|item| &item["song"]))?;
                if !tracks.is_empty() {
                    return Ok(recommendations(tracks));
                }
            }
        }
        let metadata = self.metadata(app, id).await?;
        let artists = metadata.as_ref().map(|song| js::at(song, "primary_artists_id"));
        if let Some(artists) = artists.filter(|artists| js::truthy(artists)) {
            let artists = js::encode_uri_component(&js::to_text(artists));
            let song = js::encode_uri_component(id);
            let params = [
                ("__call", "search.artistOtherTopSongs"),
                ("api_version", "4"),
                ("ctx", "wap6dot0"),
                ("artist_ids", artists.as_str()),
                ("song_id", song.as_str()),
                ("language", "unknown"),
            ];
            let songs = self.api(app, &params).await?;
            let tracks = parse_all(songs.as_array().into_iter().flatten())?;
            if !tracks.is_empty() {
                return Ok(recommendations(tracks));
            }
        }
        Ok(empty())
    }

    async fn recommend(&self, app: &App, query: &str) -> Value {
        let mut id = query.to_owned();
        if !regex_is_match!("^[A-Za-z0-9_,-]+$", query) {
            let found = self.search_songs(app, query).await;
            match found_tracks(&found).first().map(|track| js::at(track, "info.identifier")) {
                Some(first) if js::truthy(first) => id = js::to_text(first),
                _ => return empty(),
            }
        }
        self.station(app, &id).await.unwrap_or_else(|reason| {
            log!("error", "JioSaavn", "Recommendations error: {reason}");
            failed(&reason)
        })
    }

    async fn list(&self, app: &App, kind: &str, id: &str) -> Loaded {
        let listed = if kind == "featured" || kind == "s/playlist" { "playlist" } else { kind };
        let limit = if kind == "artist" { ("n_song", &self.artist_limit) } else { ("n", &self.playlist_limit) };
        let params =
            [("__call", "webapi.get"), ("api_version", "4"), ("token", id), ("type", listed), (limit.0, limit.1)];
        let data = self.api(app, &params).await?;
        let list = data["list"].as_array().or_else(|| data["topSongs"].as_array());
        let tracks = parse_all(list.into_iter().flatten())?;
        if tracks.is_empty() {
            return Ok(empty());
        }
        let mut name = match data["title"].as_str() {
            Some(title) => title.to_owned(),
            None => either([&data["name"]]).map(js::to_text).unwrap_or_default(),
        };
        if kind == "artist" {
            name.push_str("'s Top Tracks");
        }
        Ok(json!({
            "loadType": "playlist",
            "data": {"info": {"name": clean(&name), "selectedTrack": 0}, "tracks": tracks}
        }))
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        let Some(found) = LINK.captures(url) else { return Ok(empty()) };
        let group = |name: &str| found.name(name).map(|found| found.as_str()).unwrap_or_default();
        let (kind, id) = (group("type"), group("id"));
        log!("debug", "JioSaavn", "Resolving {kind} with ID: {id}");
        if kind != "song" {
            return self.list(app, kind, id).await;
        }
        let song = self.metadata(app, id).await.and_then(|song| song.as_ref().map(parse).transpose());
        Ok(match song {
            Ok(Some(Some(track))) => json!({"loadType": "track", "data": track}),
            Ok(_) => empty(),
            Err(reason) => {
                log!("error", "JioSaavn", "Resolve error: {reason}");
                failed(&reason)
            }
        })
    }

    async fn direct(&self, app: &App, track: &TrackInfo) -> Loaded {
        let Some(song) = self.metadata(app, &track.identifier).await? else {
            return Ok(exception("Track metadata not found", "common"));
        };
        let encrypted = js::at(&song, "encrypted_media_url");
        if !js::truthy(encrypted) {
            return Ok(exception("No encrypted_media_url found", "fault"));
        }
        let mut url = decrypt(&js::to_text(encrypted))?;
        if matches!(&song["320kbps"], Value::Bool(true)) || song["320kbps"] == "true" {
            url = url.replacen("_96.mp4", "_320.mp4", 1);
        }
        Ok(json!({"url": url, "protocol": "https", "format": "mp4", "additionalData": {}}))
    }

    async fn stream(&self, app: &App, track: &TrackInfo) -> Loaded {
        log!("debug", "JioSaavn", "Fetching stream for: {}", track.identifier);
        match self.direct(app, track).await {
            Ok(result) => return Ok(result),
            Err(reason) => log!(
                "warn",
                "JioSaavn",
                "Direct stream failed for {}: {reason}. Falling back to default search.",
                track.title
            ),
        }
        let found = app.sources.search_with_default(app, &format!("{} {}", track.title, track.author)).await;
        let tracks = found_tracks(&found);
        let Some(best) = matching::best(tracks, track, &matching::Options::default()) else {
            return Ok(exception("No suitable alternative found.", "fault"));
        };
        let same = |other: &&Value| {
            let (a, b) = (info_of(&other["info"]), info_of(&best["info"]));
            a.title == b.title && a.author == b.author && a.length == b.length
        };
        let chosen = tracks.iter().find(same).unwrap_or(best);
        play_copy(app, chosen, json!({"info": chosen["info"]}), Want::default()).await
    }
}

impl Source for JioSaavn {
    fn traits(&self) -> Traits {
        Traits {
            search_terms: &["jssearch", "jsrec"],
            patterns: vec![Regex::clone(&LINK)],
            priority: 60,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async {
            log!("info", "JioSaavn", "JioSaavn source initialized.");
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move {
            Ok(if term == "jsrec" { self.recommend(app, query).await } else { self.search_songs(app, query).await })
        }
        .boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move { self.load(app, url).await }.boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let call = Call::get(request.url).via(self.proxy.clone()).http1();
            let refusal = |status| (status != 200).then(|| format!("Failed to load stream: {status}"));
            Ok(streams::fetch(app, call, refusal).await?.typed("mp4"))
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

    #[test]
    fn links_decrypt_like_the_original() {
        let encrypted = "ID2ieOjCrwfgWvL5sXl4B1ImC5QfbsDyrAiOSrkeoqjwbBHKJyt4ayxk6kf+nJqhwGp5fDBU7ynzsjiLV2lhVg==";
        assert_eq!(decrypt("not8"), Err(String::from("Invalid DES block size")));
        assert_eq!(
            decrypt(encrypted),
            Ok(String::from(
                "https://aac.saavncdn.com0\u{fffd}\u{c8b2}\u{f}\u{fffd}\u{17}\u{fffd}?\u{fffd}X\u{fffd}\u{a}\u{fffd}\u{1b}\u{1a}\u{13}\u{fffd}h\u{7f}\u{fffd}\u{fffd}|\u{fffd}\u{fffd}\u{fffd}\u{fffd}\u{fffd}6\u{fffd}\u{fffd}{\u{60e}\u{fffd}\u{fffd}ak\u{fffd}"
            ))
        );
    }
}
