use futures_util::FutureExt;
use serde_json::{Value, json};

use super::{Provider, Wanted, ttml};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::{Call, parse_json};
use crate::sources::{Loaded, Task, empty};

const SITE: &str = "https://unison.betterlyrics.org";

pub struct Unison;

fn text<'a>(value: &'a Value, path: &str) -> Option<&'a str> {
    js::at(value, path).as_str().filter(|text| !text.is_empty())
}

fn query(wanted: &Wanted<'_>) -> String {
    let info = wanted.info;
    let encoded = js::encode_uri_component;
    if !info.identifier.is_empty() && matches!(info.source_name.as_str(), "youtube" | "ytmusic") {
        return format!("v={}", encoded(&info.identifier));
    }
    match info.isrc.as_deref().filter(|isrc| !isrc.is_empty()) {
        Some(isrc) => format!("isrc={}", encoded(isrc)),
        None => format!("song={}&artist={}", encoded(&info.title), encoded(&info.author)),
    }
}

async fn search(app: &App, wanted: &Wanted<'_>) -> Loaded {
    let reply = app.net.request(&Call::get(format!("{SITE}/lyrics?{}", query(wanted)))).await?;
    if reply.failed() || reply.status != 200 {
        return Ok(empty());
    }
    let body = if reply.body.is_string() { parse_json(reply.text())? } else { reply.body };
    let data = js::at(&body, "data");
    let is_ttml = text(data, "format").is_some_and(|format| format.to_lowercase().contains("ttml"));
    let Some(xml) = text(data, "lyrics").filter(|_| is_ttml && js::truthy(js::at(&body, "success"))) else {
        return Ok(empty());
    };
    let (synced, lines) = ttml::read(xml);
    if lines.is_empty() {
        return Ok(empty());
    }
    let id = text(data, "videoId").unwrap_or(&wanted.info.identifier);
    let mut credit = json!({"name": "Unison", "url": format!("{SITE}/song/{}", js::encode_uri_component(id))});
    if let Some(key) = text(data, "submitter.keyId") {
        credit["submitter"] = json!({
            "name": text(data, "submitter.displayName").unwrap_or("Unison contributor"),
            "url": format!("{SITE}/curator/{}", js::encode_uri_component(key))
        });
    }
    let name = text(data, "song").unwrap_or(&wanted.info.title);
    Ok(json!({
        "loadType": "lyrics",
        "data": {"name": name, "synced": synced, "lines": lines, "attribution": credit}
    }))
}

impl Provider for Unison {
    fn lyrics<'a>(&'a self, app: &'a App, wanted: &'a Wanted<'a>) -> Task<'a, Loaded> {
        async move {
            Ok(search(app, wanted).await.unwrap_or_else(|reason| {
                log!("debug", "Lyrics", "Unison lookup failed: {reason}");
                empty()
            }))
        }
        .boxed()
    }
}
