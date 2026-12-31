use futures_util::FutureExt;
use lazy_regex::regex_replace_all;
use serde_json::{Value, json};

use super::{Provider, Wanted, ttml};
use crate::app::{App, VERSION};
use crate::js;
use crate::log;
use crate::net::{Call, parse_json};
use crate::sources::{Loaded, Task, empty};

const SITE: &str = "https://lrc.red";

pub struct LrcRed;

fn text<'a>(value: &'a Value, path: &str) -> Option<&'a str> {
    js::at(value, path).as_str().filter(|text| !text.is_empty())
}

fn plain(text: &str) -> String {
    let text = text.to_lowercase();
    js::trim(&regex_replace_all!(r"[^\p{L}\p{N}]+", &text, " ")).to_owned()
}

fn best<'a>(hits: &'a Value, title: &str, artist: &str) -> Option<&'a str> {
    let hits = hits.as_array().map(Vec::as_slice).unwrap_or_default();
    let same = |hit: &Value, name: &str, wanted: &str| plain(text(hit, name).unwrap_or_default()) == plain(wanted);
    let titled = |hit: &&Value| same(hit, "title", title);
    let hit = hits.iter().find(|hit| titled(hit) && same(hit, "artist", artist)).or_else(|| hits.iter().find(titled));
    text(hit?, "isrc")
}

async fn fetch(app: &App, url: &str) -> Result<Option<Value>, String> {
    let call = Call::get(url).header("User-Agent", format!("rustlink/{VERSION}"));
    let reply = app.net.request(&call).await?;
    let is_found = reply.error.is_none() && reply.status == 200;
    Ok(is_found.then_some(reply.body))
}

async fn fetch_json(app: &App, url: &str) -> Result<Option<Value>, String> {
    match fetch(app, url).await? {
        Some(Value::String(text)) => parse_json(&text).map(Some),
        body => Ok(body),
    }
}

async fn search(app: &App, wanted: &Wanted<'_>) -> Loaded {
    let info = wanted.info;
    let mut isrc = info.isrc.as_deref().map(js::trim).filter(|isrc| !isrc.is_empty()).map(str::to_owned);
    if isrc.is_none() {
        let query = js::encode_uri_component(&format!("{} {}", info.author, info.title));
        let found = fetch_json(app, &format!("{SITE}/search.json?q={query}")).await?.unwrap_or_default();
        isrc = best(js::at(&found, "hits"), &info.title, &info.author).map(str::to_owned);
    }
    let Some(isrc) = isrc else { return Ok(empty()) };
    let page = format!("{SITE}/s/{}", js::encode_uri_component(&isrc));
    let song = fetch_json(app, &format!("{page}.json")).await?.unwrap_or_default();
    let Some(file) = text(&song, "files.ttml") else { return Ok(empty()) };
    let Some(Value::String(xml)) = fetch(app, file).await? else { return Ok(empty()) };
    let (synced, lines) = ttml::read(&xml);
    if lines.is_empty() {
        return Ok(empty());
    }
    Ok(json!({
        "loadType": "lyrics",
        "data": {
            "name": text(&song, "title").unwrap_or(&info.title),
            "synced": synced,
            "lines": lines,
            "attribution": {"name": "lrc.red", "url": text(&song, "page").unwrap_or(&page)}
        }
    }))
}

impl Provider for LrcRed {
    fn lyrics<'a>(&'a self, app: &'a App, wanted: &'a Wanted<'a>) -> Task<'a, Loaded> {
        async move {
            Ok(search(app, wanted).await.unwrap_or_else(|reason| {
                log!("debug", "Lyrics", "lrc.red lookup failed: {reason}");
                empty()
            }))
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hit_by_the_artist_comes_first() {
        let hit = |isrc: &str, title: &str, artist: &str| json!({"isrc": isrc, "title": title, "artist": artist});
        let hits = json!([hit("1", "Halo!", "Other"), hit("2", "halo", "Beyoncé"), hit("3", "Halo (Live)", "Beyoncé")]);
        assert_eq!(best(&hits, "Halo", "Beyoncé"), Some("2"));
        assert_eq!(best(&hits, "Halo", "Nobody"), Some("1"));
        assert_eq!(best(&hits, "Hello", "Beyoncé"), None);
    }
}
