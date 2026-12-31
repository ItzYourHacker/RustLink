use futures_util::FutureExt;
use lazy_regex::regex_replace;
use serde_json::{Map, Value, json};

use super::{Provider, Wanted};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::Call;
use crate::sources::{Loaded, Task, empty};
use crate::track::number;

pub struct YouTube;

fn decoded(text: &str) -> String {
    text.replace("&amp;#39;", "'").replace("&quot;", "\"").replace("&amp;", "&")
}

fn code(caption: &Value) -> &str {
    js::at(caption, "languageCode").as_str().unwrap_or_default()
}

fn usual(captions: &[Value]) -> Option<&Value> {
    captions
        .iter()
        .find(|caption| code(caption).starts_with("en"))
        .or_else(|| captions.iter().find(|caption| js::at(caption, "kind") != "asr"))
        .or_else(|| captions.first())
}

fn pick(captions: &[Value], language: Option<&str>) -> Option<Value> {
    let Some(language) = language else { return usual(captions).cloned() };
    if let Some(caption) = captions.iter().find(|caption| code(caption) == language) {
        return Some(caption.clone());
    }
    let mut caption = usual(captions)?.clone();
    if js::truthy(js::at(&caption, "isTranslatable")) {
        caption["baseUrl"] = format!("{}&tlang={language}", js::to_text(js::at(&caption, "baseUrl"))).into();
        caption["name"] = format!("{} (Translated to {language})", js::to_text(js::at(&caption, "name"))).into();
        caption["languageCode"] = language.into();
    }
    Some(caption)
}

fn lines(events: &[Value]) -> Vec<Value> {
    events
        .iter()
        .filter_map(|event| {
            let segments = js::at(event, "segs").as_array().map_or(&[][..], Vec::as_slice);
            let part = |segment: &Value| js::at(segment, "utf8").as_str().unwrap_or_default().to_owned();
            let text = decoded(&segments.iter().map(part).collect::<String>());
            if js::trim(&text).is_empty() {
                return None;
            }
            let start = js::at(event, "tStartMs").as_f64().unwrap_or(f64::NAN);
            let words = segments.iter().map(|segment| {
                let offset = js::at(segment, "tOffsetMs").as_f64().unwrap_or_default();
                json!({"text": decoded(&part(segment)), "timestamp": number(start + offset), "duration": 0})
            });
            Some(json!({
                "text": text,
                "time": number(start),
                "duration": number(js::at(event, "dDurationMs").as_f64().unwrap_or_default()),
                "words": words.collect::<Vec<_>>()
            }))
        })
        .collect()
}

impl Provider for YouTube {
    fn lyrics<'a>(&'a self, app: &'a App, wanted: &'a Wanted<'a>) -> Task<'a, Loaded> {
        async move {
            let title = &wanted.info.title;
            let Some(captions) = js::at(wanted.plugin, "captions").as_array() else {
                log!("debug", "Lyrics", "No captions found for {title} after resolving.");
                return Ok(empty());
            };
            let Some(caption) = pick(captions, wanted.language) else { return Ok(empty()) };
            let base = js::to_text(js::at(&caption, "baseUrl"));
            let url = if base.contains("fmt=") {
                regex_replace!("fmt=[^&]+", &base, "fmt=json3").into_owned()
            } else {
                format!("{base}&fmt=json3")
            };
            let reply = app.net.request(&Call::get(&url)).await?;
            if reply.error.is_some() || reply.status != 200 {
                let reason = reply.error.unwrap_or_else(|| reply.status.to_string());
                log!("error", "Lyrics", "Failed to fetch lyrics content from {url}: {reason}");
                return Ok(empty());
            }
            let Some(events) = js::at(&reply.body, "events").as_array() else {
                log!("warn", "Lyrics", "Invalid lyrics format received for {title}");
                return Ok(empty());
            };
            let languages = captions.iter().map(|caption| {
                let fields = [("code", "languageCode"), ("name", "name"), ("isTranslatable", "isTranslatable")];
                let known =
                    fields.iter().filter_map(|(name, from)| Some(((*name).to_owned(), caption.get(from)?.clone())));
                Value::from(known.collect::<Map<_, _>>())
            });
            Ok(json!({
                "loadType": "lyrics",
                "data": {
                    "name": js::at(&caption, "name"),
                    "synced": true,
                    "lang": js::at(&caption, "languageCode"),
                    "lines": lines(events),
                    "langs": languages.collect::<Vec<_>>()
                }
            }))
        }
        .boxed()
    }
}
