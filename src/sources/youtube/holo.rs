use indexmap::IndexMap;
use lazy_regex::{regex, regex_captures};
use serde_json::{Map, Value, json};
use time::format_description::well_known::Rfc3339;

use super::parse::{all_formats, audio_formats, audio_tracks, caption_tracks, filled};
use super::{YouTube, find};
use crate::app::App;
use crate::dates;
use crate::js;
use crate::log;
use crate::track;

const LINKS: &[(&str, &[&str])] = &[
    ("spotify", &["spotify.com"]),
    ("appleMusic", &["apple.com"]),
    ("soundcloud", &["soundcloud.com"]),
    ("bandcamp", &["bandcamp.com"]),
    ("deezer", &["deezer.com"]),
    ("tidal", &["tidal.com"]),
    ("amazonMusic", &["amazon.com/music", "music.amazon"]),
    ("youtubeMusic", &["music.youtube.com"]),
];
const SITES: &[&str] = &[".com", ".net", ".org", ".io"];

fn clock(milliseconds: f64) -> String {
    if milliseconds.is_nan() || milliseconds == 0.0 {
        return String::from("🔴 LIVE");
    }
    let seconds = (milliseconds / 1000.0).floor() as i64;
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 { format!("{hours}:{minutes:02}:{seconds:02}") } else { format!("{minutes}:{seconds:02}") }
}

fn date_of(text: &Value) -> Option<String> {
    let text = filled(text)?;
    let milliseconds = dates::parse(text)?;
    let time = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(milliseconds) * 1_000_000).ok()?;
    let shown = time.format(&Rfc3339).ok()?;
    let base = shown.split(['.', 'Z']).next()?;
    Some(format!("{base}.{:03}Z", milliseconds.rem_euclid(1000)))
}

fn external_links(description: &str) -> Value {
    let mut links: Map<String, Value> = LINKS.iter().map(|(name, _)| ((*name).to_owned(), Value::Null)).collect();
    links.insert(String::from("website"), Value::Null);
    let mut other = Vec::new();
    for found in regex!(r"(?i)https?://[^\s]+").find_iter(description) {
        let url = found.as_str().strip_suffix([',', ';', ')']).unwrap_or(found.as_str());
        if let Some((name, _)) = LINKS.iter().find(|(_, hosts)| hosts.iter().any(|host| url.contains(host))) {
            links.insert((*name).to_owned(), url.into());
        } else if !url.contains("youtube.com") && !url.contains("youtu.be") {
            if links["website"].is_null() && SITES.iter().any(|site| url.contains(site)) {
                links.insert(String::from("website"), url.into());
            } else {
                other.push(Value::from(url));
            }
        }
    }
    if !other.is_empty() {
        links.insert(String::from("other"), other.into());
    }
    if links.values().all(Value::is_null) { Value::Null } else { links.into() }
}

fn video_qualities(streaming: &Value) -> Vec<Value> {
    let mut best: IndexMap<&str, Value> = IndexMap::new();
    for format in all_formats(streaming) {
        let mime = js::at(format, "mimeType").as_str().unwrap_or_default();
        let (Some(quality), Some(bitrate)) =
            (filled(js::at(format, "qualityLabel")), js::at(format, "bitrate").as_f64().filter(|rate| *rate != 0.0))
        else {
            continue;
        };
        let worse = best.get(quality).is_some_and(|known| bitrate <= known["bitrate"].as_f64().unwrap_or_default());
        if !mime.starts_with("video/") || worse {
            continue;
        }
        let codec = regex_captures!(r#"codecs="([^"]+)""#, mime).map_or("unknown", |(_, codec)| codec);
        let mut entry = json!({"quality": quality, "bitrate": js::at(format, "bitrate")});
        for name in ["fps", "mimeType", "width", "height"] {
            entry[name] = js::at(format, name).clone();
        }
        entry["codec"] = codec.split('.').next().into();
        if !js::at(format, "itag").is_null() {
            entry["itag"] = js::at(format, "itag").clone();
        }
        entry["container"] = mime.split(';').next().and_then(|kind| kind.split('/').nth(1)).into();
        for name in ["averageBitrate", "contentLength"] {
            entry[name] = js::at(format, name).clone();
        }
        best.insert(quality, entry);
    }
    let mut qualities: Vec<Value> = best.into_values().collect();
    qualities.sort_by_key(|entry| entry["quality"].as_str().and_then(js::parse_int).unwrap_or_default());
    qualities
}

fn address(thumbnail: Option<&Value>) -> Option<&str> {
    filled(js::at(thumbnail?, "url"))?.split('?').next()
}

fn holo(info: &Value, response: &Value) -> Result<Value, String> {
    let details = js::at(response, "videoDetails");
    let micro = js::at(response, "microformat.playerMicroformatRenderer");
    let text = |value: &Value| filled(value).unwrap_or_default().to_owned();
    let count = |value: &Value| filled(value).and_then(js::parse_int).unwrap_or_default();
    let title = js::at(info, "title").as_str().unwrap_or_default();
    let author = filled(js::at(details, "author")).or_else(|| js::at(info, "author").as_str()).unwrap_or_default();
    let source = js::at(info, "sourceName").as_str().unwrap_or_default();
    let site = if source == "ytmusic" { "https://music.youtube.com" } else { "https://www.youtube.com" };
    let description = text(js::at(details, "shortDescription"));
    let channel_id = filled(js::at(details, "channelId"));
    let channel_url = channel_id.map(|id| format!("https://www.youtube.com/channel/{id}"));
    let thumbnails = js::at(details, "thumbnail.thumbnails").as_array().map(Vec::as_slice).unwrap_or_default();
    let artwork = filled(js::at(info, "artworkUrl")).unwrap_or_default();
    let smallest = address(thumbnails.first()).unwrap_or(artwork);
    let published = [js::at(details, "publishDate"), js::at(micro, "publishDate"), js::at(micro, "uploadDate")];
    let streaming = js::at(response, "streamingData");
    let keywords = js::at(details, "keywords").as_array().cloned().unwrap_or_default();
    let channel = json!({
        "name": author,
        "id": channel_id,
        "url": channel_url,
        "icon": null,
        "banner": null,
        "subscribers": null,
        "verified": false,
        "description": null,
        "videoCount": null,
        "featuredVideo": null,
        "links": []
    });
    let plugin = json!({
        "type": "holo",
        "accessibility": format!("{title} by {author}"),
        "description": description,
        "isSeekable": js::at(info, "isSeekable"),
        "isLive": js::truthy(js::at(details, "isLiveContent")),
        "isExplicit": false,
        "duration": clock(js::to_number(js::at(info, "length"))),
        "sourceName": source,
        "sourceUrl": site,
        "internalId": js::at(info, "identifier"),
        "isrc": text(js::at(info, "isrc")),
        "views": count(js::at(details, "viewCount")),
        "likes": count(js::at(micro, "likeCount")),
        "category": text(js::at(micro, "category")),
        "publishedAt": published.into_iter().find_map(date_of).unwrap_or_default(),
        "thumbnailDefault": smallest,
        "thumbnailMedium": address(thumbnails.get(1)).unwrap_or(smallest),
        "thumbnailHigh": address(thumbnails.last()).unwrap_or(artwork),
        "channelName": author,
        "channelId": channel_id.unwrap_or_default(),
        "channelUrl": channel_url.unwrap_or_default(),
        "channelVerified": false,
        "keywords": js::stringify(&keywords),
        "externalLinks": js::stringify(&external_links(&description)),
        "videoQualities": js::stringify(&video_qualities(streaming)),
        "audioFormats": js::stringify(&audio_formats(streaming)),
        "audioTracks": js::stringify(&audio_tracks(streaming)),
        "captions": js::stringify(&caption_tracks(js::at(response, "captions"))),
        "channel": js::stringify(&channel)
    });
    let encoded = track::encode(&super::info_of(info), &[])?;
    Ok(json!({"encoded": encoded, "info": info, "pluginInfo": plugin}))
}

impl YouTube {
    pub async fn holo_track(&self, app: &App, track: &Value) -> Option<Value> {
        let info = js::at(track, "info");
        let id = js::at(info, "identifier").as_str()?;
        let reply = self.player(app, find("Web")?, &self.viewer(app, true), id, Vec::new(), None).await;
        let built = match reply {
            Ok(reply) if !reply.body.is_object() || js::truthy(js::at(&reply.body, "error")) => return None,
            Ok(reply) => holo(info, &reply.body),
            Err(reason) => Err(reason),
        };
        match built {
            Ok(mut built) => {
                if let Some(data) = track.get("userData") {
                    built["userData"] = data.clone();
                }
                Some(built)
            }
            Err(reason) => {
                log!("error", "YouTube", "Failed to resolve Holo track: {reason}");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_read_like_a_clock() {
        assert_eq!([0.0, 65_000.0, 3_725_999.0].map(clock), ["🔴 LIVE", "1:05", "1:02:05"]);
    }

    #[test]
    fn dates_become_utc() {
        assert_eq!(date_of(&"2009-10-24T23:57:33-07:00".into()).as_deref(), Some("2009-10-25T06:57:33.000Z"));
        assert_eq!(date_of(&"2009-10-24".into()).as_deref(), Some("2009-10-24T00:00:00.000Z"));
        assert_eq!(date_of(&"soon".into()), None);
    }

    #[test]
    fn links_are_sorted_by_site() {
        let links =
            external_links("a https://open.spotify.com/x, b http://band.org/a https://z.dev/1 https://youtu.be/2");
        assert_eq!(links["spotify"], "https://open.spotify.com/x");
        assert_eq!(links["website"], "http://band.org/a");
        assert_eq!(links["other"], json!(["https://z.dev/1"]));
        assert_eq!(external_links("nothing"), Value::Null);
    }
}
