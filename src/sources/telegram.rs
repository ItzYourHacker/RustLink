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

static MESSAGE: Lazy<Regex> = lazy_regex!(r"https?://(?:t\.me|telegram\.me|telegram\.dog)/([^/]+)/([0-9]+)");
const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

pub struct Telegram;

fn failed(message: &str) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": "fault"}})
}

fn author_of(html: &str) -> &str {
    let found =
        regex_captures!(r#"class="tgme_widget_message_author[^>]*>[\s\S]*?<span dir="auto">([^<]+)</span>"#, html);
    found.map_or("Telegram Channel", |(_, author)| js::trim(author))
}

fn description_of(html: &str) -> String {
    let Some((_, text)) = regex_captures!(r#"class="tgme_widget_message_text[^>]*>([\s\S]*?)</div>"#, html) else {
        return String::new();
    };
    let lines = regex_replace_all!(r"<br\s*/?>"i, text, "\n");
    js::trim(&regex_replace_all!("<[^>]*>", &lines, "")).to_owned()
}

fn duration_ms(html: &str) -> f64 {
    let found = regex_captures!(r"<time[^>]+duration[^>]*>([0-9:]+)</time>", html)
        .or_else(|| regex_captures!(r#"class="tgme_widget_message_video_duration">([0-9:]+)</time>"#, html));
    let Some((_, text)) = found else { return 0.0 };
    let parts: Option<Vec<f64>> = text.split(':').map(|part| js::parse_int(part).map(|n| n as f64)).collect();
    match parts.as_deref() {
        Some([hours, minutes, seconds]) => (hours * 3600.0 + minutes * 60.0 + seconds) * 1000.0,
        Some([minutes, seconds]) => (minutes * 60.0 + seconds) * 1000.0,
        _ => 0.0,
    }
}

fn embedded(url: &str) -> Result<String, String> {
    let mut target = Url::parse(url).map_err(|_| String::from("Invalid URL"))?;
    let mut pairs: Vec<(String, String)> = target.query_pairs().into_owned().collect();
    match pairs.iter().position(|(name, _)| name == "embed") {
        Some(first) => {
            pairs[first].1 = String::from("1");
            let mut index = 0;
            pairs.retain(|(name, _)| {
                index += 1;
                name != "embed" || index == first + 1
            });
        }
        None => pairs.push((String::from("embed"), String::from("1"))),
    }
    target.query_pairs_mut().clear().extend_pairs(pairs);
    Ok(target.into())
}

impl Telegram {
    async fn load(&self, app: &App, url: &str) -> Loaded {
        let Some((channel, message)) = MESSAGE
            .captures(url)
            .and_then(|found| Some((found.get(1)?.as_str().to_owned(), found.get(2)?.as_str().to_owned())))
        else {
            return Ok(empty());
        };
        let call = Call::get(embedded(url)?).header("User-Agent", AGENT).header("Accept-Encoding", "identity").http1();
        let reply = app.net.request(&call).await?;
        let Some(body) = reply.body.as_str().filter(|_| !reply.failed()) else {
            let status = format!("Telegram embed request returned status {}", reply.status);
            return Ok(failed(&reply.error.unwrap_or(status)));
        };
        let author = author_of(body);
        let description = description_of(body);
        let first_line = description.split('\n').next().unwrap_or_default();
        let title = match first_line {
            "" => format!("Telegram Video {message}"),
            line => line.to_owned(),
        };
        let mut tracks = Vec::new();
        let mut rest = body;
        let mut index = 0;
        while let Some(start) = rest.find(r#"<a class="tgme_widget_message_video_player"#) {
            let Some(end) = rest[start..].find("</time>") else { break };
            let block = &rest[start..start + end + "</time>".len()];
            rest = &rest[start + block.len()..];
            let number = index;
            index += 1;
            let Some((_, video)) = regex_captures!(r#"<video[^>]+src="([^"]+)""#, block) else { continue };
            let artwork =
                regex_captures!(r#"tgme_widget_message_video_thumb"[^>]+background-image:url\('([^']+)'\)"#, block);
            let info = json!({
                "identifier": format!("{channel}/{message}/{number}"),
                "isSeekable": true,
                "author": author,
                "length": track::number(duration_ms(block)),
                "isStream": false,
                "position": 0,
                "title": if number == 0 { title.clone() } else { format!("{title} (Video {})", number + 1) },
                "uri": url,
                "artworkUrl": artwork.map(|(_, artwork)| artwork),
                "isrc": null,
                "sourceName": "telegram",
                "details": []
            });
            tracks.push(track_of(info, json!({"directUrl": video}))?);
        }
        if tracks.is_empty() {
            return Ok(empty());
        }
        if regex_find!(r"[?&]single", url).is_some() || tracks.len() == 1 {
            return Ok(json!({"loadType": "track", "data": tracks.swap_remove(0)}));
        }
        Ok(json!({
            "loadType": "playlist",
            "data": {"info": {"name": title, "selectedTrack": 0}, "pluginInfo": {}, "tracks": tracks}
        }))
    }

    async fn loaded(&self, app: &App, url: &str) -> Loaded {
        self.load(app, url).await.or_else(|reason| Ok(failed(&reason)))
    }
}

impl Source for Telegram {
    fn traits(&self) -> Traits {
        Traits { patterns: vec![Regex::clone(&MESSAGE)], priority: 80, ..Traits::default() }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async {
            log!("info", "Sources", "Loaded Telegram source.");
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, _app: &'a App, _query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async { Ok(empty()) }.boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move { self.loaded(app, url).await }.boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let call = Call::get(request.url).http1();
            Ok(streams::fetch(app, call, |status| {
                (status != 200).then(|| format!("Telegram returned status {status}"))
            })
            .await?
            .typed("video/mp4"))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move {
            let result = self.loaded(app, track.uri.as_deref().unwrap_or_default()).await?;
            let chosen = match js::at(&result, "loadType").as_str() {
                Some("track") => Some(js::at(&result, "data")),
                Some("playlist") => {
                    let last = track.identifier.split('/').next_back().unwrap_or_default();
                    let index = js::parse_int(last).and_then(|index| usize::try_from(index).ok());
                    let tracks = js::at(&result, "data.tracks").as_array();
                    tracks.and_then(|tracks| index.and_then(|index| tracks.get(index)).or_else(|| tracks.first()))
                }
                _ => None,
            };
            Ok(match chosen {
                Some(chosen) => {
                    json!({"url": js::at(chosen, "pluginInfo.directUrl"), "protocol": "https", "format": "mp4"})
                }
                None => failed("Failed to get track URL"),
            })
        }
        .boxed()
    }
}
