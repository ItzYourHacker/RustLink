use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures, regex_find, regex_replace_all};
use serde_json::{Value, json};
use url::Url;

use super::{Audio, Loaded, Source, Task, Traits, Want, empty, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::Call;
use crate::streams::{self, StreamRequest};
use crate::track::{self, TrackInfo};

static TRACK: Lazy<Regex> = lazy_regex!(r"^https?://([^/]+)\.bandcamp\.com/(track|album)/([^/?]+)");
const SEARCH: &str = "https://bandcamp.com/api/bcsearch_public_api/1/autocomplete_elastic";

pub struct Bandcamp;

struct Built<'a> {
    identifier: Option<String>,
    author: Option<String>,
    length: f64,
    title: Option<String>,
    uri: String,
    artwork: Value,
    isrc: &'a Value,
}

fn problem(message: &str, severity: &str, cause: &str) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": severity, "cause": cause}})
}

fn decode(value: &str) -> String {
    let mut text = value.to_owned();
    for (from, to) in [
        ("&quot;", "\""),
        ("&#34;", "\""),
        ("&#39;", "'"),
        ("&#x27;", "'"),
        ("&apos;", "'"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&nbsp;", " "),
        ("&amp;", "&"),
    ] {
        text = text.replace(from, to);
    }
    let unit = |digits: &str, base: u32| {
        let code = digits.chars().try_fold(0_u32, |total, digit| {
            digit.to_digit(base).map(|d| (total.wrapping_mul(base).wrapping_add(d)) & 0xffff)
        });
        code.and_then(char::from_u32).unwrap_or('\u{fffd}').to_string()
    };
    let text = regex_replace_all!("&#x([0-9a-fA-F]+);", &text, |_, hex: &str| unit(hex, 16));
    regex_replace_all!("&#([0-9]+);", &text, |_, digits: &str| unit(digits, 10)).into_owned()
}

fn normalized(value: &Value) -> Option<String> {
    let value = value.as_str().filter(|value| !value.is_empty())?;
    let decoded = decode(value);
    let collapsed = regex_replace_all!(r"\s+", &decoded, " ");
    Some(js::trim(&collapsed).to_owned()).filter(|text| !text.is_empty())
}

fn duration(value: &Value) -> f64 {
    value.as_f64().filter(|seconds| *seconds != 0.0).map_or(-1.0, |seconds| js::round(seconds * 1000.0))
}

fn identifier_of(url: &str) -> String {
    TRACK.captures(url).map_or_else(|| url.to_owned(), |found| format!("{}:{}", &found[1], &found[3]))
}

fn item_identifier(item: &Value, fallback: &str) -> String {
    let id = Some(js::at(item, "track_id")).filter(|id| !id.is_null()).unwrap_or_else(|| js::at(item, "id"));
    if id.is_null() || id == "" { identifier_of(fallback) } else { js::to_text(id) }
}

fn artwork_url(id: &Value) -> Option<String> {
    (!id.is_null() && id != "").then(|| format!("https://f4.bcbits.com/img/a{}_10.jpg", js::to_text(id)))
}

fn build(built: Built) -> Result<Value, String> {
    let trimmed = |value: Option<String>| value.map(|v| js::trim(&v).to_owned()).filter(|v| !v.is_empty());
    let info = json!({
        "identifier": trimmed(built.identifier).unwrap_or_else(|| identifier_of(&built.uri)),
        "isSeekable": true,
        "author": trimmed(built.author).unwrap_or_else(|| String::from("Unknown Artist")),
        "length": track::number(built.length),
        "isStream": false,
        "position": 0,
        "title": trimmed(built.title).unwrap_or_else(|| String::from("Unknown Title")),
        "uri": built.uri,
        "artworkUrl": built.artwork,
        "isrc": built.isrc,
        "sourceName": "bandcamp",
        "details": []
    });
    track_of(info, json!({}))
}

fn tralbum(page: &str) -> Option<Value> {
    let (_, payload) = regex_captures!(r#"data-tralbum="([^"]*)""#, page)?;
    if payload.is_empty() {
        return None;
    }
    crate::net::parse_json(&decode(payload))
        .inspect_err(|reason| log!("warn", "Sources", "Failed to parse BandCamp tralbum payload: {reason}"))
        .ok()
}

fn linked_data(page: &str) -> Value {
    regex_captures!(r#"<script\s+type="application/ld\+json"\s*>([\s\S]*?)</script>"#, page)
        .and_then(|(_, body)| serde_json::from_str(js::trim(body)).ok())
        .unwrap_or_default()
}

fn stream_in(page: &str, id: &str) -> Option<String> {
    if let Some(data) = tralbum(page) {
        let list = js::at(&data, "trackinfo").as_array();
        let wanted = |item: &&Value| {
            ["track_id", "id"].iter().any(|key| item.get(key).map_or("undefined".into(), js::to_text) == id)
        };
        let found = list.and_then(|list| {
            let exact = (!id.is_empty()).then(|| list.iter().find(wanted)).flatten();
            exact.or_else(|| list.first())
        });
        let file = found.and_then(|item| item.get("file")?.get("mp3-128")?.as_str());
        if let Some(url) = file.filter(|url| !url.is_empty()) {
            return Some(decode(url));
        }
    }
    regex_find!(r#"https?://t4\.bcbits\.com/stream/[^"'\s]+"#, &decode(page)).map(str::to_owned)
}

fn playlist_or_track(url: &str, page: &str) -> Loaded {
    let data = tralbum(page).unwrap_or_default();
    let linked = linked_data(page);
    let list = js::at(&data, "trackinfo").as_array().filter(|list| !list.is_empty());
    let Some(list) = list else {
        log!("warn", "Sources", "No 'tralbum' data found on BandCamp for: {url}");
        return Ok(empty());
    };
    let artwork = artwork_url(js::at(&data, "art_id"))
        .map(Value::from)
        .unwrap_or_else(|| Some(js::at(&linked, "image")).filter(|v| v.is_string()).cloned().unwrap_or_default());
    let author = normalized(js::at(&data, "artist"))
        .or_else(|| normalized(js::at(&linked, "byArtist.name")))
        .unwrap_or_else(|| String::from("Unknown Artist"));
    let isrc =
        Some(js::at(&data, "current.isrc")).filter(|v| !v.is_null()).unwrap_or_else(|| js::at(&linked, "isrcCode"));
    let item = |item: &Value, uri: String, isrc| {
        build(Built {
            identifier: Some(item_identifier(item, &uri)),
            author: Some(author.clone()),
            length: duration(js::at(item, "duration")),
            title: normalized(js::at(item, "title")),
            uri,
            artwork: artwork.clone(),
            isrc,
        })
    };
    if list.len() > 1 {
        let tracks = list
            .iter()
            .filter_map(|entry| {
                let link = entry.get("title_link")?.as_str().filter(|link| !link.is_empty())?;
                let absolute = Url::parse(url).ok()?.join(link).ok()?;
                Some(item(entry, absolute.into(), &Value::Null))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if tracks.is_empty() {
            return Ok(empty());
        }
        let name = normalized(js::at(&data, "current.title")).unwrap_or_else(|| String::from("BandCamp Playlist"));
        return Ok(json!({
            "loadType": "playlist",
            "data": {"info": {"name": name, "selectedTrack": 0}, "pluginInfo": {}, "tracks": tracks}
        }));
    }
    match list.first() {
        Some(entry) => Ok(json!({"loadType": "track", "data": item(entry, url.to_owned(), isrc)?})),
        None => Ok(empty()),
    }
}

impl Bandcamp {
    async fn page(&self, app: &App, url: &str) -> Result<Result<String, String>, String> {
        let reply = app.net.request(&Call::get(url)).await?;
        if let Some(reason) = reply.error {
            return Ok(Err(reason));
        }
        if reply.status != 200 {
            return Ok(Err(reply.status.to_string()));
        }
        Ok(Ok(reply.body.as_str().map_or_else(|| js::stringify(&reply.body), str::to_owned)))
    }

    async fn find(&self, app: &App, query: &str) -> Loaded {
        let body = json!({"search_text": query, "search_filter": "t", "full_page": true, "fan_id": null});
        let reply = match app.net.request(&Call::post(SEARCH, body).plain()).await {
            Ok(reply) => reply,
            Err(reason) => return Ok(problem(&reason, "fault", "Request Failed")),
        };
        if reply.error.is_some() || reply.status != 200 {
            let message =
                reply.error.unwrap_or_else(|| format!("BandCamp search API returned status {}.", reply.status));
            return Ok(problem(&message, "fault", "Request Failed"));
        }
        let parsed = match &reply.body {
            Value::String(text) => serde_json::from_str::<Value>(text).unwrap_or_default(),
            other => other.clone(),
        };
        let results = js::at(&parsed, "auto.results").as_array().filter(|results| !results.is_empty());
        let Some(results) = results else {
            log!("debug", "Sources", "No results found on BandCamp for: \"{query}\"");
            return Ok(empty());
        };
        let limit = app.setting("search.maxResults").as_u64().filter(|limit| *limit > 0).unwrap_or(10) as usize;
        let tracks = results
            .iter()
            .filter(|item| js::truthy(js::at(item, "name")) && js::truthy(js::at(item, "item_url_path")))
            .take(limit)
            .map(|item| {
                let id = js::at(item, "id");
                let art = js::at(item, "art_id");
                build(Built {
                    identifier: (!id.is_null()).then(|| js::to_text(id)),
                    author: Some(js::at(item, "band_name")).filter(|v| js::truthy(v)).map(js::to_text),
                    length: -1.0,
                    title: Some(js::to_text(js::at(item, "name"))),
                    uri: js::to_text(js::at(item, "item_url_path")),
                    artwork: if js::truthy(art) {
                        artwork_url(art).map(Value::from).unwrap_or_default()
                    } else {
                        js::at(item, "img").clone()
                    },
                    isrc: &Value::Null,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        if tracks.is_empty() {
            log!("warn", "Sources", "Search results found on BandCamp, but no tracks could be parsed.");
            return Ok(empty());
        }
        log!("debug", "Sources", "Found {} tracks on BandCamp for: \"{query}\"", tracks.len());
        Ok(json!({"loadType": "search", "data": tracks}))
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        match self.page(app, url).await? {
            Ok(page) => playlist_or_track(url, &page),
            Err(reason) => {
                log!("error", "Sources", "Failed to fetch BandCamp page: {reason}");
                log!("warn", "Sources", "Failed to fetch BandCamp page for: {url}");
                Ok(empty())
            }
        }
    }

    async fn stream(&self, app: &App, track: &TrackInfo) -> Loaded {
        let url = track.uri.clone().unwrap_or_else(|| String::from("null"));
        let page = match self.page(app, &url).await? {
            Ok(page) => page,
            Err(reason) => {
                let message = format!("Failed to fetch track page: {reason}");
                return Ok(problem(&message, "fault", "Request Failed"));
            }
        };
        Ok(match stream_in(&page, &track.identifier) {
            Some(url) => json!({"url": url, "protocol": "https", "format": "mp3"}),
            None => problem("No stream URL was found in the page content.", "fault", "Stream Extraction Failed"),
        })
    }
}

impl Source for Bandcamp {
    fn traits(&self) -> Traits {
        Traits { search_terms: &["bcsearch"], patterns: vec![Regex::clone(&TRACK)], priority: 90, ..Traits::default() }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async {
            log!("info", "Sources", "Loaded BandCamp source.");
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move { self.find(app, query).await.or_else(|reason| Ok(problem(&reason, "fault", "Exception"))) }.boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move { self.load(app, url).await.or_else(|reason| Ok(problem(&reason, "fault", "Exception"))) }.boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let call = Call::get(request.url).header("Referer", request.track.uri.as_deref().unwrap_or_default());
            let refusal =
                |status| (status != 200).then(|| format!("BandCamp returned an invalid stream status: {status}"));
            streams::fetch(app, call, refusal).await
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move {
            self.stream(app, track).await.or_else(|reason| Ok(problem(&reason, "fault", "Stream Extraction Failed")))
        }
        .boxed()
    }
}
