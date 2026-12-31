use std::collections::HashSet;

use indexmap::IndexMap;
use lazy_regex::{regex, regex_captures, regex_is_match, regex_replace};
use serde_json::{Map, Value, json};

use crate::app::App;
use crate::js;
use crate::log;
use crate::net::Call;
use crate::sources::{Loaded, track_of};
use crate::track::{TrackInfo, number};

const UNKNOWN_TITLE: &str = "Unknown Title";
const UNKNOWN_AUTHOR: &str = "Unknown Artist";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum UrlKind {
    Video,
    Shorts,
    Playlist,
    Unknown,
}

pub fn url_kind(url: &str, music: bool) -> UrlKind {
    if regex_is_match!(r"[?&]list=", url) {
        UrlKind::Playlist
    } else if music {
        if regex_is_match!(r"^https?://music\.youtube\.com/watch\?v=[A-Za-z0-9_-]+", url) {
            UrlKind::Video
        } else {
            UrlKind::Unknown
        }
    } else if regex_is_match!(r"^https?://(?:music\.)?(?:www\.)?youtube\.com/watch\?v=[A-Za-z0-9_-]+", url)
        || regex_is_match!(r"^https?://youtu\.be/[A-Za-z0-9_-]+", url)
    {
        UrlKind::Video
    } else if regex_is_match!(r"^https?://(?:www\.)?youtube\.com/shorts/[A-Za-z0-9_-]+", url) {
        UrlKind::Shorts
    } else {
        UrlKind::Unknown
    }
}

pub fn video_id(url: &str) -> Option<&str> {
    regex_captures!(r"(?:v=|/shorts/|youtu\.be/)([^&?]+)", url).map(|(_, id)| id)
}

pub fn list_parameter(url: &str) -> Option<&str> {
    regex_captures!(r"[?&]list=([A-Za-z0-9_-]+)", url).map(|(_, id)| id)
}

pub fn video_parameter(url: &str) -> Option<&str> {
    regex_captures!(r"[?&]v=([A-Za-z0-9_-]+)", url).map(|(_, id)| id)
}

pub fn first<'a>(value: &'a Value, paths: &[&str]) -> &'a Value {
    paths.iter().map(|path| js::at(value, path)).find(|found| !found.is_null()).unwrap_or(&Value::Null)
}

pub fn filled(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

fn runs_text(runs: &Value) -> Option<String> {
    let runs = runs.as_array().filter(|runs| !runs.is_empty())?;
    let text: String = runs.iter().map(|run| js::at(run, "text").as_str().unwrap_or_default()).collect();
    (!text.is_empty()).then_some(text)
}

fn named(text: Option<String>) -> Option<String> {
    text.filter(|text| !text.is_empty() && text != "undefined")
}

fn plain_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => named(Some(text.clone())),
        other => runs_text(js::at(other, "runs")).or_else(|| filled(js::at(other, "simpleText")).map(str::to_owned)),
    }
}

struct Renderer {
    kind: &'static str,
    data: Value,
}

fn renderer(item: &Value, music: bool) -> Option<Renderer> {
    if music {
        let data = first(
            item,
            &["musicResponsiveListItemRenderer", "playlistPanelVideoRenderer", "musicTwoColumnItemRenderer"],
        );
        if !data.is_null() {
            return Some(Renderer { kind: "track", data: data.clone() });
        }
    }
    const KINDS: &[(&str, &str)] = &[
        ("videoRenderer", "track"),
        ("compactVideoRenderer", "track"),
        ("playlistRenderer", "playlist"),
        ("compactPlaylistRenderer", "playlist"),
        ("channelRenderer", "channel"),
        ("playlistPanelVideoRenderer", "track"),
        ("playlistVideoRenderer", "track"),
        ("gridVideoRenderer", "track"),
    ];
    for (key, kind) in KINDS {
        let data = js::at(item, key);
        if js::truthy(data) {
            return Some(Renderer { kind, data: data.clone() });
        }
    }
    let model = js::at(item, "elementRenderer.newElement.type.componentType.model");
    let channel = js::at(model, "compactChannelModel");
    let data = first(model, &["compactChannelModel.compactChannelData", "compactPlaylistModel.compactPlaylistData"]);
    if js::truthy(data) {
        let kind = if js::truthy(channel) { "channel" } else { "playlist" };
        return Some(Renderer { kind, data: data.clone() });
    }
    js::truthy(js::at(item, "videoId")).then(|| Renderer { kind: "track", data: item.clone() })
}

fn thumbnail(data: &Value, video: Option<&str>) -> Option<String> {
    let music = js::at(data, "thumbnail.musicThumbnailRenderer.thumbnail.thumbnails");
    let regular = js::at(data, "thumbnail.thumbnails");
    let mut found = None;
    if let Some(list) = music.as_array().filter(|list| !list.is_empty()) {
        found = filled(js::at(&list[0], "url")).map(|url| regex_replace!("=.*", url, "=w1000-h1000").into_owned());
    } else if let Some(last) = regular.as_array().and_then(|list| list.last()) {
        found = filled(js::at(last, "url")).filter(|url| url.contains("maxresdefault")).map(str::to_owned);
    }
    found.or_else(|| video.map(|id| format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg")))
}

fn metadata(response: &Value) -> (Option<String>, Option<String>) {
    let named_text = |path: &str| named(js::at(response, path).as_str().map(str::to_owned));
    let title = named_text("videoDetails.title");
    let author = named_text("videoDetails.author");
    let micro = js::at(response, "microformat.playerMicroformatRenderer");
    let title = title.or_else(|| match js::at(micro, "title") {
        Value::String(text) => Some(text.clone()).filter(|text| !text.is_empty()),
        other => plain_text(other),
    });
    let author = author.or_else(|| filled(js::at(micro, "ownerChannelName")).map(str::to_owned));
    (title, author)
}

fn clock_to_ms(text: &str) -> f64 {
    let total = text.split(':').fold(0.0, |total, part| total * 60.0 + js::parse_number(part));
    if total.is_nan() { 0.0 } else { total * 1000.0 }
}

fn length_and_stream(text: Option<&str>, seconds: &Value, live: &Value) -> (f64, bool) {
    if js::truthy(live) {
        return (-1.0, true);
    }
    if let Some(text) = text.filter(|text| regex_is_match!("[:0-9]+", text)) {
        let length = clock_to_ms(text);
        return (length, !length.is_finite() || length <= 0.0);
    }
    if js::truthy(seconds) {
        let length = js::parse_int(&js::to_text(seconds)).map_or(f64::NAN, |seconds| seconds as f64 * 1000.0);
        return (length, false);
    }
    (0.0, true)
}

fn collection(kind: &str, data: &Value, source: Option<&str>) -> Option<Loaded> {
    let title =
        filled(js::at(data, "attributedTitle.content")).map(str::to_owned).or_else(|| match js::at(data, "title") {
            Value::String(text) => Some(text.clone()).filter(|text| !text.is_empty()),
            other => plain_text(other),
        });
    let text_or_zero = |runs: &str, plain: &str| {
        runs_text(js::at(data, runs)).unwrap_or_else(|| {
            let value = js::at(data, plain);
            if js::truthy(value) { js::to_text(value) } else { String::from("0") }
        })
    };
    let source = source.unwrap_or("youtube");
    let info = |id: &str, author: &str, title: &str, uri: String| {
        json!({
            "identifier": id,
            "isSeekable": false,
            "author": author,
            "length": 0,
            "isStream": false,
            "position": 0,
            "title": title,
            "uri": uri,
            "artworkUrl": thumbnail(data, None),
            "isrc": null,
            "sourceName": source
        })
    };
    if kind == "channel" {
        let id = first(
            data,
            &[
                "channelId",
                "onTap.innertubeCommand.browseEndpoint.browseId",
                "endpoint.innertubeCommand.browseEndpoint.browseId",
            ],
        );
        let id = filled(id)?;
        let title =
            title.or_else(|| runs_text(js::at(data, "displayName.runs"))).unwrap_or_else(|| UNKNOWN_TITLE.to_owned());
        let handle = js::at(data, "handle");
        let plugin = json!({
            "type": "channel_result",
            "videoCount": text_or_zero("videoCountText.runs", "videoCount"),
            "subscriberCount": text_or_zero("subscriberCountText.runs", "subscriberCount"),
            "handle": if handle.is_null() { String::new() } else { js::to_text(handle) }
        });
        return Some(track_of(info(id, &title, &title, format!("https://www.youtube.com/channel/{id}")), plugin));
    }
    let id = filled(js::at(data, "playlistId"))?;
    let title = title.unwrap_or_else(|| UNKNOWN_TITLE.to_owned());
    let author = match js::at(data, "authorName") {
        Value::String(name) => Some(name.clone()).filter(|name| !name.is_empty()),
        _ => runs_text(js::at(data, "longBylineText.runs")).or_else(|| runs_text(js::at(data, "shortBylineText.runs"))),
    };
    let author = author.unwrap_or_else(|| UNKNOWN_AUTHOR.to_owned());
    let plugin = json!({"type": "playlist_result", "videoCount": text_or_zero("videoCountText.runs", "videoCount")});
    Some(track_of(info(id, &author, &title, format!("https://www.youtube.com/playlist?list={id}")), plugin))
}

struct Described {
    title: String,
    author: String,
    length: f64,
    is_stream: bool,
    artwork: Option<String>,
    uri: String,
}

fn column_runs(data: &Value, index: usize) -> &Value {
    js::at(
        js::at(data, "flexColumns").get(index).unwrap_or(&Value::Null),
        "musicResponsiveListItemFlexColumnRenderer.text.runs",
    )
}

fn clock_run(runs: &Value) -> Option<String> {
    let clock = regex!("^[0-9]{1,2}:[0-9]{2}(:[0-9]{2})?$");
    runs.as_array()?
        .iter()
        .filter_map(|run| js::at(run, "text").as_str())
        .find(|text| clock.is_match(text))
        .map(str::to_owned)
}

fn describe_music(item: &Value, data: &Value, id: &str) -> Described {
    let safe = |value: &Value, fallback: &str| if value.is_null() { fallback.to_owned() } else { js::to_text(value) };
    let mut title = runs_text(js::at(data, "title.runs"))
        .or_else(|| filled(js::at(data, "title.simpleText")).map(str::to_owned))
        .unwrap_or_else(|| safe(js::at(data, "title"), UNKNOWN_TITLE));
    if title == UNKNOWN_TITLE && js::at(data, "flexColumns").is_array() {
        title = runs_text(column_runs(data, 0)).unwrap_or_else(|| UNKNOWN_TITLE.to_owned());
    }
    let byline = ["subtitle.runs", "longBylineText.runs", "shortBylineText.runs"]
        .iter()
        .map(|path| js::at(data, path))
        .find(|runs| runs.as_array().is_some_and(|runs| !runs.is_empty()));
    let mut author = match byline {
        Some(runs) => safe(js::at(runs, "0.text"), UNKNOWN_AUTHOR),
        None => safe(js::at(data, "author"), UNKNOWN_AUTHOR),
    };
    if author == UNKNOWN_AUTHOR && js::at(data, "flexColumns").is_array() {
        author = safe(js::at(column_runs(data, 1), "0.text"), UNKNOWN_AUTHOR);
    }
    let clock = clock_run(js::at(data, "subtitle.runs"))
        .or_else(|| plain_text_first(js::at(data, "lengthText")))
        .or_else(|| {
            let columns = js::at(data, "flexColumns").as_array().map_or(0, Vec::len);
            (0..columns).find_map(|index| clock_run(column_runs(data, index)))
        });
    let (length, is_stream) =
        length_and_stream(clock.as_deref(), js::at(item, "lengthSeconds"), js::at(item, "isLive"));
    Described {
        title,
        author,
        length,
        is_stream,
        artwork: thumbnail(data, Some(id)),
        uri: format!("https://music.youtube.com/watch?v={id}"),
    }
}

fn plain_text_first(value: &Value) -> Option<String> {
    filled(js::at(value, "simpleText")).map(str::to_owned).or_else(|| runs_text(js::at(value, "runs")))
}

async fn oembed(app: &App, id: &str) -> Option<(Option<String>, Option<String>, Option<String>)> {
    let url = format!("https://www.youtube.com/oembed?url=https://www.youtube.com/watch?v={id}&format=json");
    match app.net.request(&Call::get(url)).await {
        Ok(reply) if reply.status == 200 && reply.body.is_object() => {
            let text = |name: &str| filled(js::at(&reply.body, name)).map(str::to_owned);
            Some((text("title"), text("author_name"), text("thumbnail_url")))
        }
        Ok(_) => None,
        Err(reason) => {
            log!("debug", "fetchOEmbedMetadata", "Failed to fetch oEmbed data: {reason}");
            None
        }
    }
}

async fn describe_video(app: &App, data: &Value, response: Option<&Value>, id: &str) -> Described {
    let (full_title, full_author) = response.map(metadata).unwrap_or_default();
    let title = full_title
        .or_else(|| match js::at(data, "title") {
            Value::String(text) if text != "undefined" => Some(text.clone()),
            _ => None,
        })
        .or_else(|| {
            let endscreen =
                "videoDetails.endscreen.endscreenRenderer.elements.1.endscreenElementRenderer.title.simpleText";
            named(
                runs_text(js::at(data, "title.runs"))
                    .or_else(|| response.and_then(|full| filled(js::at(full, endscreen))).map(str::to_owned))
                    .or_else(|| filled(js::at(data, "title.simpleText")).map(str::to_owned)),
            )
        });
    let author = full_author
        .or_else(|| {
            Some(js::at(data, "author")).filter(|author| js::truthy(author) && *author != "undefined").map(js::to_text)
        })
        .or_else(|| {
            named(
                runs_text(first(data, &["longBylineText.runs", "shortBylineText.runs", "ownerText.runs"])).or_else(
                    || response.and_then(|full| filled(js::at(full, "videoDetails.author"))).map(str::to_owned),
                ),
            )
        });
    let external =
        if response.is_some() && (title.is_none() || author.is_none()) { oembed(app, id).await } else { None };
    let (outer_title, outer_author, outer_thumbnail) = external.unwrap_or_default();
    let clock = plain_text_first(js::at(data, "lengthText"));
    let (length, is_stream) =
        length_and_stream(clock.as_deref(), js::at(data, "lengthSeconds"), js::at(data, "isLive"));
    Described {
        title: outer_title.or(title).unwrap_or_else(|| UNKNOWN_TITLE.to_owned()),
        author: outer_author.or(author).unwrap_or_else(|| UNKNOWN_AUTHOR.to_owned()),
        length,
        is_stream,
        artwork: outer_thumbnail
            .map(|url| url.replacen("hqdefault.jpg", "mqdefault.jpg", 1))
            .or_else(|| thumbnail(data, Some(id))),
        uri: format!("https://www.youtube.com/watch?v={id}"),
    }
}

pub async fn build_track(
    app: &App,
    item: &Value,
    kind: &str,
    source: Option<&str>,
    response: Option<&Value>,
) -> Result<Option<Value>, String> {
    if !js::truthy(item) {
        log!("warn", "buildTrack", "itemData is null or undefined");
        return Ok(None);
    }
    let music = kind == "ytmusic";
    let found = renderer(item, music);
    if let Some(found) = found.as_ref().filter(|found| found.kind != "track") {
        return collection(found.kind, &found.data, source).transpose();
    }
    let data = found.map(|found| found.data).unwrap_or_default();
    let id = first(&data, &["playlistItemData.videoId", "navigationEndpoint.watchEndpoint.videoId", "videoId"]);
    let id = filled(id).or_else(|| filled(js::at(item, "videoId")));
    let Some(id) = id else {
        log!("warn", "buildTrack", "Could not extract videoId from item data");
        return Ok(None);
    };
    let described =
        if music { describe_music(item, &data, id) } else { describe_video(app, &data, response, id).await };
    let source = source.unwrap_or(if music { "ytmusic" } else { "youtube" });
    let info = json!({
        "identifier": id,
        "isSeekable": !described.is_stream,
        "author": described.author,
        "length": number(described.length),
        "isStream": described.is_stream,
        "position": 0,
        "title": described.title,
        "uri": described.uri,
        "artworkUrl": described.artwork,
        "isrc": null,
        "sourceName": source
    });
    let streaming = response.map_or(&Value::Null, |response| js::at(response, "streamingData"));
    let captions = response.map_or(&Value::Null, |response| js::at(response, "captions"));
    let plugin = json!({
        "captions": js::stringify(&caption_tracks(captions)),
        "audioFormats": js::stringify(&audio_formats(streaming)),
        "audioTracks": js::stringify(&audio_tracks(streaming))
    });
    track_of(info, plugin).map(Some)
}

pub fn all_formats(streaming: &Value) -> impl Iterator<Item = &Value> {
    ["formats", "adaptiveFormats"].into_iter().flat_map(|name| js::at(streaming, name).as_array().into_iter().flatten())
}

fn put(map: &mut Map<String, Value>, name: &str, value: &Value) {
    if !value.is_null() {
        map.insert(name.to_owned(), value.clone());
    }
}

pub fn audio_formats(streaming: &Value) -> Vec<Value> {
    let mut best: IndexMap<String, (f64, Value)> = IndexMap::new();
    for format in all_formats(streaming) {
        let mime = js::at(format, "mimeType").as_str().unwrap_or_default();
        let bitrate = js::at(format, "bitrate");
        if !mime.starts_with("audio/") || !js::truthy(bitrate) {
            continue;
        }
        let quality = filled(js::at(format, "audioQuality")).unwrap_or("UNKNOWN");
        let rate = bitrate.as_f64().unwrap_or_default();
        if best.get(quality).is_some_and(|(top, _)| rate <= *top) {
            continue;
        }
        let codec = regex_captures!(r#"codecs="([^"]+)""#, mime).map_or("unknown", |(_, codec)| codec);
        let container = mime.split(';').next().and_then(|kind| kind.split('/').nth(1));
        let mut entry = Map::new();
        put(&mut entry, "itag", js::at(format, "itag"));
        put(&mut entry, "mimeType", js::at(format, "mimeType"));
        put(&mut entry, "bitrate", bitrate);
        for name in ["averageBitrate", "audioQuality", "audioSampleRate", "audioChannels"] {
            entry.insert(name.to_owned(), js::at(format, name).clone());
        }
        entry.insert(String::from("codec"), codec.into());
        entry.insert(String::from("container"), container.into());
        for name in ["contentLength", "loudnessDb"] {
            entry.insert(name.to_owned(), js::at(format, name).clone());
        }
        best.insert(quality.to_owned(), (rate, Value::Object(entry)));
    }
    let mut list: Vec<(f64, Value)> = best.into_values().collect();
    list.sort_by(|a, b| b.0.total_cmp(&a.0));
    list.into_iter().map(|(_, value)| value).collect()
}

pub fn audio_tracks(streaming: &Value) -> Vec<Value> {
    let mut seen = HashSet::new();
    all_formats(streaming)
        .map(|format| js::at(format, "audioTrack"))
        .filter(|track| js::truthy(track))
        .filter(|track| seen.insert(js::at(track, "id").to_string()))
        .map(|track| {
            let mut entry = Map::new();
            put(&mut entry, "id", js::at(track, "id"));
            put(&mut entry, "name", js::at(track, "displayName"));
            entry.insert(String::from("isDefault"), js::truthy(js::at(track, "audioIsDefault")).into());
            entry.insert(String::from("isAutoDubbed"), js::truthy(js::at(track, "isAutoDubbed")).into());
            Value::Object(entry)
        })
        .collect()
}

pub fn chapters(results: &Value, track: &TrackInfo) -> Vec<Value> {
    let list = |value: &Value, path: &str| js::at(value, path).as_array().cloned().unwrap_or_default();
    let sections =
        list(results, "contents.twoColumnSearchResultsRenderer.primaryContents.sectionListRenderer.contents");
    let mut videos = sections.iter().flat_map(|section| list(section, "itemSectionRenderer.contents"));
    let Some(video) = videos.find(|item| js::at(item, "videoRenderer.videoId") == track.identifier.as_str()) else {
        return Vec::new();
    };
    let cards =
        "videoRenderer.expandableMetadata.expandableMetadataRenderer.expandedContent.horizontalCardListRenderer.cards";
    let marks: Vec<(String, f64, Value)> = list(&video, cards)
        .iter()
        .filter_map(|card| {
            let card = js::at(card, "macroMarkersListItemRenderer");
            let label = |name: &str| {
                let value = js::at(card, name);
                filled(first(value, &["simpleText", "runs.0.text"])).map(str::to_owned)
            };
            let time = label("timeDescription")?;
            let seconds = time.split(':').fold(0.0, |total, part| total * 60.0 + js::parse_number(part));
            let thumbnails = Some(js::at(card, "thumbnail.thumbnails")).filter(|list| js::truthy(list)).cloned();
            Some((label("title")?, seconds * 1000.0, thumbnails.unwrap_or_else(|| json!([]))))
        })
        .collect();
    let ends = marks.iter().skip(1).map(|(_, start, _)| *start).chain([track.length]);
    let build = |((title, start, thumbnails), end): (&(String, f64, Value), f64)| {
        json!({
            "title": title,
            "startTime": number(*start),
            "thumbnails": thumbnails,
            "duration": number(end - start),
            "endTime": number(end)
        })
    };
    marks.iter().zip(ends).map(build).collect()
}

pub fn caption_tracks(captions: &Value) -> Vec<Value> {
    let list = js::at(captions, "playerCaptionsTracklistRenderer.captionTracks");
    let describe = |caption: &Value| {
        let mut entry = Map::new();
        put(&mut entry, "languageCode", js::at(caption, "languageCode"));
        put(&mut entry, "name", js::at(caption, "name.simpleText"));
        entry.insert(String::from("isTranslatable"), js::truthy(js::at(caption, "isTranslatable")).into());
        put(&mut entry, "baseUrl", js::at(caption, "baseUrl"));
        put(&mut entry, "kind", js::at(caption, "kind"));
        Value::Object(entry)
    };
    list.as_array().into_iter().flatten().map(describe).collect()
}
