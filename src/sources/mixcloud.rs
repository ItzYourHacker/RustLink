use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures};
use serde_json::{Map, Value, json};

use super::{Audio, Loaded, Source, Task, Traits, Want, empty, lenient_base64, track_of};
use crate::app::App;
use crate::hls::{self, Hls};
use crate::js;
use crate::log;
use crate::net::Call;
use crate::streams::{self, AudioStream, StreamRequest};
use crate::track::{self, TrackInfo};

static PLAYLIST: Lazy<Regex> = lazy_regex!(r"https?://(?:(?:www|beta|m)\.)?mixcloud\.com/([^/]+)/playlists/([^/]+)/?"i);
static USER: Lazy<Regex> =
    lazy_regex!(r"https?://(?:(?:www|beta|m)\.)?mixcloud\.com/([^/]+)/(uploads|favorites|listens|stream)?/?"i);
const KEY: &[u8] = b"IFYOUWANTTHEARTISTSTOGETPAIDDONOTDOWNLOADFROMMIXCLOUD";
const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
const CACHE_MS: i64 = 6 * 60 * 60 * 1000;
const NODE: &str = "audioLength name url owner { displayName username } picture(width: 1024, height: 1024) { url } streamInfo { hlsUrl url }";

pub struct Mixcloud;

fn cast(url: &str) -> Option<(&str, &str)> {
    let (_, user, rest) = regex_captures!(r"https?://(?:(?:www|beta|m)\.)?mixcloud\.com/([^/]+)/(.*)"is, url)?;
    let reserved = ["stream", "uploads", "favorites", "listens", "playlists"];
    let taken =
        reserved.iter().any(|word| rest.get(..word.len()).is_some_and(|start| start.eq_ignore_ascii_case(word)));
    let slug = rest.split('/').next().unwrap_or_default();
    (!taken && !slug.is_empty()).then_some((user, slug))
}

fn path_parts(url: &str) -> (String, String) {
    let path = url.split("mixcloud.com/").nth(1).unwrap_or_default();
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    let mut next = || parts.next().unwrap_or("unknown").to_owned();
    (next(), next())
}

fn text_or(value: &Value, otherwise: &str) -> String {
    if js::truthy(value) { js::to_text(value) } else { otherwise.to_owned() }
}

fn milliseconds(value: &Value) -> Value {
    track::number(value.as_f64().map_or(0.0, |seconds| js::round(seconds * 1000.0).max(0.0)))
}

fn parse(node: &Value) -> Loaded {
    let url = text_or(&node["url"], "");
    let (user, slug) = path_parts(&url);
    let identifier = format!("{user}_{slug}");
    let uri = if url.is_empty() { format!("https://www.mixcloud.com/{identifier}") } else { url };
    let artwork = js::at(node, "picture.url");
    let info = json!({
        "identifier": identifier,
        "isSeekable": true,
        "author": text_or(js::at(node, "owner.displayName"), &user),
        "length": milliseconds(&node["audioLength"]),
        "isStream": false,
        "position": 0,
        "title": text_or(&node["name"], "Unknown"),
        "uri": uri,
        "artworkUrl": if js::truthy(artwork) { artwork.clone() } else { Value::Null },
        "isrc": null,
        "sourceName": "mixcloud"
    });
    let mut plugin = Map::new();
    for (name, from) in [("encryptedHls", "hlsUrl"), ("encryptedUrl", "url")] {
        if let Some(value) = node["streamInfo"].get(from) {
            plugin.insert(name.to_owned(), value.clone());
        }
    }
    track_of(info, Value::Object(plugin))
}

fn found(item: &Value) -> Loaded {
    let url = text_or(&item["url"], "");
    let (user, slug) = path_parts(&url);
    let artwork = [js::at(item, "pictures.large"), js::at(item, "pictures.medium")];
    let info = json!({
        "identifier": format!("{user}_{slug}"),
        "isSeekable": true,
        "author": text_or(js::at(item, "user.name"), &user),
        "length": milliseconds(&item["audio_length"]),
        "isStream": false,
        "position": 0,
        "title": text_or(&item["name"], "Unknown"),
        "uri": url,
        "artworkUrl": artwork.into_iter().find(|url| js::truthy(url)),
        "isrc": null,
        "sourceName": "mixcloud"
    });
    track_of(info, json!({}))
}

fn object(body: Value) -> Value {
    let body = match body.as_str() {
        Some(text) => serde_json::from_str(text).unwrap_or_default(),
        None => body,
    };
    if body.is_object() { body } else { Value::Null }
}

fn failed(message: &str) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": "fault"}})
}

fn decrypt(encrypted: &str) -> String {
    let plain: Vec<u8> =
        lenient_base64(encrypted).iter().zip(KEY.iter().cycle()).map(|(byte, key)| byte ^ key).collect();
    String::from_utf8_lossy(&plain).into_owned()
}

fn page_limit(app: &App) -> usize {
    app.setting("playback.maxPlaylistLength").as_u64().filter(|limit| *limit > 0).unwrap_or(1000) as usize
}

fn after(cursor: &Option<String>) -> String {
    cursor.as_ref().map(|cursor| format!(", after: \"{cursor}\"")).unwrap_or_default()
}

fn take_page<'a>(
    list: &'a Value,
    node: impl Fn(&'a Value) -> &'a Value,
    tracks: &mut Vec<Value>,
    limit: usize,
    cursor: &mut Option<String>,
) -> Result<bool, String> {
    for edge in list["edges"].as_array().into_iter().flatten() {
        let node = node(edge);
        if !js::truthy(&node["url"]) {
            continue;
        }
        tracks.push(parse(node)?);
        if tracks.len() >= limit {
            break;
        }
    }
    let end = js::at(list, "pageInfo.endCursor");
    *cursor = js::truthy(end).then(|| js::to_text(end));
    Ok(js::at(list, "pageInfo.hasNextPage") == &Value::Bool(true))
}

impl Mixcloud {
    async fn graph(&self, app: &App, query: &str) -> Result<(u16, Value), String> {
        let url = format!("https://app.mixcloud.com/graphql?query={}", js::encode_uri_component(query));
        let reply = app.net.request(&Call::get(url).header("User-Agent", AGENT)).await?;
        Ok((reply.status, object(reply.body)))
    }

    async fn find(&self, app: &App, query: &str) -> Loaded {
        let url = format!("https://api.mixcloud.com/search/?q={}&type=cloudcast", js::encode_uri_component(query));
        let reply = app.net.request(&Call::get(url).header("User-Agent", AGENT).plain().http1()).await?;
        if let Some(reason) = reply.error {
            return Err(reason);
        }
        let body = object(reply.body);
        if reply.status != 200 || !js::truthy(&body["data"]) {
            log!("warn", "Mixcloud", "Search API returned status {}", reply.status);
            return Ok(empty());
        }
        let items = body["data"].as_array().ok_or("body.data.map is not a function")?;
        let mut tracks = items.iter().map(found).collect::<Result<Vec<_>, _>>()?;
        tracks.retain(|track| js::at(track, "info.uri").as_str().is_some_and(|uri| !uri.is_empty()));
        tracks.truncate(app.setting("search.maxResults").as_u64().filter(|limit| *limit > 0).unwrap_or(10) as usize);
        Ok(if tracks.is_empty() { empty() } else { json!({"loadType": "search", "data": tracks}) })
    }

    async fn single(&self, app: &App, url: &str) -> Loaded {
        let Some((user, slug)) = cast(url) else { return Ok(empty()) };
        let query = format!(
            "{{\n        cloudcastLookup(lookup: {{username: \"{user}\", slug: \"{slug}\"}}) {{\n          audioLength\n          name\n          url\n          owner {{ displayName username }}\n          picture(width: 1024, height: 1024) {{ url }}\n          streamInfo {{ hlsUrl url }}\n          restrictedReason\n        }}\n      }}"
        );
        let (status, body) = self.graph(app, &query).await?;
        let cloudcast = js::at(&body, "data.cloudcastLookup");
        if status != 200 || !js::truthy(cloudcast) {
            return Ok(empty());
        }
        let restricted = &cloudcast["restrictedReason"];
        if js::truthy(restricted) {
            return Err(format!("Track restricted: {}", js::to_text(restricted)));
        }
        Ok(json!({"loadType": "track", "data": parse(cloudcast)?}))
    }

    async fn playlist(&self, app: &App, user: &str, slug: &str) -> Loaded {
        let limit = page_limit(app);
        let mut tracks = Vec::new();
        let mut cursor = None;
        let mut name = String::from("Mixcloud Playlist");
        let mut more = true;
        while more && tracks.len() < limit {
            let after = after(&cursor);
            let query = format!(
                "{{\n        playlistLookup(lookup: {{username: \"{user}\", slug: \"{slug}\"}}) {{\n          name\n          items(first: 100{after}) {{\n            edges {{\n              node {{\n                cloudcast {{\n                  audioLength\n                  name\n                  url\n                  owner {{ displayName username }}\n                  picture(width: 1024, height: 1024) {{ url }}\n                  streamInfo {{ hlsUrl url }}\n                }}\n              }}\n            }}\n            pageInfo {{ endCursor hasNextPage }}\n          }}\n        }}\n      }}"
            );
            let (status, body) = self.graph(app, &query).await?;
            let playlist = js::at(&body, "data.playlistLookup");
            if status != 200 || !js::truthy(&playlist["items"]) {
                break;
            }
            name = text_or(&playlist["name"], &name);
            let items = &playlist["items"];
            more = take_page(items, |edge| js::at(edge, "node.cloudcast"), &mut tracks, limit, &mut cursor)?;
        }
        if tracks.is_empty() {
            return Ok(empty());
        }
        Ok(json!({"loadType": "playlist", "data": {"info": {"name": name, "selectedTrack": 0}, "tracks": tracks}}))
    }

    async fn collection(&self, app: &App, user: &str, kind: &str) -> Loaded {
        let limit = page_limit(app);
        let mut tracks = Vec::new();
        let mut cursor = None;
        let mut name = user.to_owned();
        let mut more = true;
        while more && tracks.len() < limit {
            let after = after(&cursor);
            let node = if kind == "stream" { format!("... on Cloudcast {{ {NODE} }}") } else { NODE.to_owned() };
            let query = format!(
                "{{\n        userLookup(lookup: {{username: \"{user}\"}}) {{\n          displayName\n          {kind}(first: 100{after}) {{\n            edges {{\n              node {{\n                {node}\n              }}\n            }}\n            pageInfo {{ endCursor hasNextPage }}\n          }}\n        }}\n      }}"
            );
            let (status, body) = self.graph(app, &query).await?;
            let found = js::at(&body, "data.userLookup");
            let list = &found[kind];
            if status != 200 || !js::truthy(list) {
                break;
            }
            name = text_or(&found["displayName"], &name);
            more = take_page(list, |edge| &edge["node"], &mut tracks, limit, &mut cursor)?;
        }
        if tracks.is_empty() {
            return Ok(empty());
        }
        let title = format!("{name} ({kind})");
        Ok(json!({"loadType": "playlist", "data": {"info": {"name": title, "selectedTrack": 0}, "tracks": tracks}}))
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        let group =
            |found: &lazy_regex::regex::Captures, index: usize| found.get(index).map(|group| group.as_str().to_owned());
        let (what, result) = if cast(url).is_some() {
            ("Track", self.single(app, url).await)
        } else if let Some(found) = PLAYLIST.captures(url) {
            let (user, slug) = (group(&found, 1).unwrap_or_default(), group(&found, 2).unwrap_or_default());
            ("Playlist", self.playlist(app, &user, &slug).await)
        } else if let Some(found) = USER.captures(url) {
            let user = group(&found, 1).unwrap_or_default();
            let kind = group(&found, 2).unwrap_or_else(|| String::from("uploads"));
            ("User", self.collection(app, &user, &kind).await)
        } else {
            return Ok(empty());
        };
        result.or_else(|reason| {
            log!("error", "Mixcloud", "{what} resolution failed: {reason}");
            Ok(failed(&reason))
        })
    }

    async fn stream(&self, app: &App, track: &TrackInfo, refresh: bool) -> Loaded {
        let key = format!("mixcloud:{}", track.identifier);
        if !refresh && let Some(cached) = app.track_cache.get(&key) {
            return Ok(cached);
        }
        let uri = track.uri.as_deref().unwrap_or_default();
        let resolved = self.single(app, uri).await.unwrap_or_else(|reason| failed(&reason));
        let plugin = |name: &str| {
            let value = js::at(&resolved, "data.pluginInfo").get(name);
            value.filter(|value| js::truthy(value)).map(js::to_text)
        };
        let result = if let Some(hls) = plugin("encryptedHls") {
            json!({"url": decrypt(&hls), "protocol": "hls", "format": "mpegts"})
        } else if let Some(url) = plugin("encryptedUrl") {
            json!({"url": decrypt(&url), "protocol": "https", "format": "m4a"})
        } else {
            return Err(String::from("No stream URL available for Mixcloud track"));
        };
        app.track_cache.set(&key, result.clone(), CACHE_MS);
        Ok(result)
    }
}

impl Source for Mixcloud {
    fn traits(&self) -> Traits {
        Traits {
            search_terms: &["mcsearch"],
            patterns: vec![Regex::clone(&PLAYLIST), Regex::clone(&USER)],
            priority: 90,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async { true }.boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move {
            self.find(app, query).await.or_else(|reason| {
                log!("error", "Mixcloud", "Search failed: {reason}");
                Ok(empty())
            })
        }
        .boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move { self.load(app, url).await }.boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let call = Call::get(request.url)
                .header("User-Agent", AGENT)
                .header("Referer", "https://www.mixcloud.com/")
                .http1();
            if request.protocol != "hls" {
                return Ok(streams::fetch(app, call, streams::any).await?.typed("m4a"));
            }
            let hls = Hls {
                url: request.url.to_owned(),
                headers: call.headers,
                proxy: None,
                segmented: true,
                start: request.start,
                rewrite: None,
            };
            Ok(AudioStream::new(hls::open(app, hls), Some(String::from("mpegts"))))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, want: Want) -> Task<'a, Loaded> {
        async move { self.stream(app, track, want.refresh).await }.boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_shows_are_told_apart_from_lists() {
        assert_eq!(cast("https://www.mixcloud.com/a/b/"), Some(("a", "b")));
        assert_eq!(cast("https://mixcloud.com/a/streaming/"), None);
        assert_eq!(cast("https://mixcloud.com/a/Uploads"), None);
        assert_eq!(cast("https://mixcloud.com/a/"), None);
    }
}
