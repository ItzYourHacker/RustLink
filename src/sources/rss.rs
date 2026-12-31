use std::cell::LazyCell;

use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures, regex_replace_all};
use serde_json::{Value, json};

use super::{Audio, Loaded, Source, Task, Traits, Want, empty, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::Call;
use crate::streams::{self, StreamRequest};
use crate::track::{self, TrackInfo};

static FEED: Lazy<Regex> = lazy_regex!(r"https?://.+(\.rss|\.rrs)(\?.*)?$"i);
static PODCAST: Lazy<Regex> = lazy_regex!(r"https?://.+/podcast/rss(\?.*)?$"i);

pub struct Rss;

fn after_name<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    text.split_at_checked(name.len()).filter(|(start, _)| start.eq_ignore_ascii_case(name)).map(|(_, rest)| rest)
}

fn opening<'a>(xml: &'a str, tag: &str) -> Option<(&'a str, &'a str)> {
    xml.match_indices('<').find_map(|(at, _)| {
        let rest = after_name(xml.get(at + 1..)?, tag)?;
        if rest.starts_with(|next: char| next.is_ascii_alphanumeric() || next == '_') {
            return None;
        }
        let (_, content) = rest.split_once('>')?;
        Some((xml.get(at..xml.len() - content.len())?, content))
    })
}

fn element<'a>(xml: &'a str, tag: &str) -> Option<(&'a str, &'a str)> {
    let (_, content) = opening(xml, tag)?;
    content.match_indices("</").find_map(|(at, closing)| {
        let rest = after_name(content.get(at + closing.len()..)?, tag)?.strip_prefix('>')?;
        Some((content.get(..at)?, rest))
    })
}

fn first_tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    element(xml, tag).map(|(content, _)| content)
}

fn items(xml: &str) -> impl Iterator<Item = &str> {
    let mut rest = xml;
    std::iter::from_fn(move || {
        let (item, after) = element(rest, "item")?;
        rest = after;
        Some(item)
    })
}

fn text_of(xml: &str, tag: &str) -> Option<String> {
    let content = first_tag(xml, tag).filter(|content| !content.is_empty())?;
    let data = regex_captures!(r"<!\[CDATA\[([\s\S]*?)\]\]>"i, content);
    Some(match data.filter(|(_, data)| !data.is_empty()) {
        Some((_, data)) => js::trim(data).to_owned(),
        None => js::trim(&regex_replace_all!("<[^>]+>", content, "")).to_owned(),
    })
}

fn attribute(tag: &str, name: &str) -> Option<String> {
    let name = lazy_regex::regex::escape(name);
    let pattern = Regex::new(&format!(r#"(?i){name}=(?:"([^"']+)"|'([^"']+)')"#)).ok()?;
    let found = pattern.captures(tag)?;
    Some(found.get(1).or_else(|| found.get(2))?.as_str().to_owned())
}

fn tag_attribute(xml: &str, tag: &str, name: &str) -> Option<String> {
    attribute(opening(xml, tag)?.0, name)
}

fn duration_ms(text: Option<&str>) -> f64 {
    let Some(text) = text.filter(|text| !text.is_empty()) else { return 0.0 };
    let text = js::trim(text);
    if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) {
        return js::parse_number(text) * 1000.0;
    }
    let parts: Option<Vec<f64>> = text.split(':').map(|part| js::parse_int(part).map(|n| n as f64)).collect();
    match parts.as_deref() {
        Some([hours, minutes, seconds]) => (hours * 3600.0 + minutes * 60.0 + seconds) * 1000.0,
        Some([minutes, seconds]) => (minutes * 60.0 + seconds) * 1000.0,
        _ => 0.0,
    }
}

fn format_of(url: &str) -> &'static str {
    let lower = url.to_lowercase();
    let path = lower.split('?').next().unwrap_or_default();
    let ends = |endings: &[&str]| endings.iter().any(|ending| path.ends_with(ending));
    if ends(&[".m4a", ".aac"]) {
        "m4a"
    } else if ends(&[".ogg", ".oga"]) {
        "ogg"
    } else if ends(&[".wav"]) {
        "wav"
    } else if ends(&[".m3u8"]) {
        "m3u8"
    } else {
        "mp3"
    }
}

fn or<'a>(value: &'a str, otherwise: &'a str) -> &'a str {
    if value.is_empty() { otherwise } else { value }
}

fn read(body: &str, url: &str) -> Loaded {
    let channel = first_tag(body, "channel").unwrap_or_default();
    let name = text_of(channel, "title").unwrap_or_else(|| String::from("RSS Feed"));
    let image = tag_attribute(channel, "itunes:image", "href")
        .or_else(|| text_of(first_tag(channel, "image").unwrap_or_default(), "url"));
    let channel_author = LazyCell::new(|| {
        let author = text_of(channel, "itunes:author").or_else(|| text_of(channel, "author"));
        author.unwrap_or_else(|| String::from("Unknown Artist"))
    });
    let mut tracks = Vec::new();
    for item in items(body).filter(|item| !item.is_empty()) {
        let title = text_of(item, "title").unwrap_or_else(|| String::from("Untitled"));
        let author = text_of(item, "itunes:author")
            .or_else(|| text_of(item, "dc:creator"))
            .unwrap_or_else(|| channel_author.clone());
        let enclosure = opening(item, "enclosure").map(|(tag, _)| tag).unwrap_or_default();
        let audio = attribute(enclosure, "url");
        let kind = attribute(enclosure, "type");
        let page = text_of(item, "link").or_else(|| audio.clone()).unwrap_or_else(|| url.to_owned());
        let identifier = text_of(item, "guid").unwrap_or_else(|| page.clone());
        let duration = text_of(item, "itunes:duration");
        let artwork = tag_attribute(item, "itunes:image", "href").or_else(|| image.clone());
        let Some(audio) = audio else { continue };
        let info = json!({
            "identifier": identifier,
            "isSeekable": true,
            "author": or(js::trim(&author), "Unknown Artist"),
            "length": track::number(duration_ms(duration.as_deref())),
            "isStream": false,
            "position": 0,
            "title": or(js::trim(&title), "Untitled"),
            "uri": audio,
            "artworkUrl": artwork,
            "isrc": null,
            "sourceName": "rss",
            "details": []
        });
        tracks.push(track_of(info, json!({"enclosureType": kind, "itemUrl": page, "feedUrl": url}))?);
    }
    if tracks.is_empty() {
        return Ok(empty());
    }
    Ok(json!({
        "loadType": "playlist",
        "data": {"info": {"name": name, "selectedTrack": 0}, "pluginInfo": {"feedUrl": url}, "tracks": tracks}
    }))
}

fn failed(message: &str, severity: &str) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": severity}})
}

impl Rss {
    async fn load(&self, app: &App, url: &str) -> Loaded {
        let reply = app.net.request(&Call::get(url).http1()).await?;
        let Some(body) = reply.body.as_str().filter(|_| !reply.failed()) else { return Ok(empty()) };
        let kind = reply.header("content-type").unwrap_or_default().to_lowercase();
        if !kind.contains("xml") && !body.contains("<rss") {
            return Ok(empty());
        }
        read(body, url)
    }
}

impl Source for Rss {
    fn traits(&self) -> Traits {
        Traits { patterns: vec![Regex::clone(&FEED), Regex::clone(&PODCAST)], priority: 50, ..Traits::default() }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async { true }.boxed()
    }

    fn search<'a>(&'a self, _app: &'a App, _query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async { Err(String::from("Source rss not found or does not support search")) }.boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            self.load(app, url).await.or_else(|reason| {
                log!("error", "RSS", "Resolve failed: {reason}");
                Ok(failed(&reason, "fault"))
            })
        }
        .boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let refusal = |status| (status != 200).then(|| format!("Failed to load RSS stream: status {status}"));
            streams::fetch(app, Call::get(request.url).http1(), refusal).await
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, _app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move {
            let Some(url) = track.uri.as_deref().filter(|url| !url.is_empty()) else {
                return Ok(failed("Missing enclosure URL.", "common"));
            };
            let protocol = if url.starts_with("https://") { "https" } else { "http" };
            Ok(json!({"url": url, "protocol": protocol, "format": format_of(url)}))
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_are_found_whatever_their_case_and_only_by_their_full_name() {
        let xml = "<itemized>no</itemized><ITEM a='1'>one</item><item></Item><item\n>two</item ></item><item>open";
        assert_eq!(items(xml).collect::<Vec<_>>(), ["one", "", "two</item >"]);
        assert_eq!(opening("é<enclosure url=\"a\"/>", "enclosure"), Some(("<enclosure url=\"a\"/>", "")));
        assert_eq!(first_tag("<itunes:author>A</itunes:author>", "author"), None);
    }

    #[test]
    fn a_long_feed_is_read_quickly() -> Result<(), String> {
        let notes = "<p>Show notes with a link.</p>".repeat(400);
        let item = |number: usize| {
            format!(
                "<item><title>Episode {number}</title><guid>{number}</guid><description><![CDATA[{notes}]]></description><enclosure url=\"https://example.com/{number}.mp3\" type=\"audio/mpeg\"/></item>"
            )
        };
        let items: String = (0..300).map(item).collect();
        let feed = format!("<rss><channel><title>Show</title>{items}</channel></rss>");
        let started = std::time::Instant::now();
        let loaded = read(&feed, "https://example.com/podcast/rss")?;
        let took = started.elapsed();
        assert_eq!(js::at(&loaded, "data.tracks").as_array().map(Vec::len), Some(300));
        assert_eq!(js::at(&loaded, "data.tracks.299.info.author"), "Unknown Artist");
        assert!(took.as_secs() < 5, "{took:?} for {} bytes", feed.len());
        Ok(())
    }
}
