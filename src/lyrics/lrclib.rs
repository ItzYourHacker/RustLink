use futures_util::FutureExt;
use serde_json::Value;

use super::{Provider, Wanted, clean, failed, found, plain_lines, timed_lines};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::{Call, parse_json};
use crate::sources::{Loaded, Task, empty};

pub struct Lrclib;

fn split(query: &str) -> Option<(String, String)> {
    let cleaned = clean(query, true);
    [" - ", " – ", " — "].iter().find_map(|separator| {
        let (artist, title) = cleaned.split_once(separator)?;
        let (artist, title) = (js::trim(artist), js::trim(title));
        (!artist.is_empty() && !title.is_empty()).then(|| (artist.to_owned(), title.to_owned()))
    })
}

fn text<'a>(item: &'a Value, name: &str) -> Option<&'a str> {
    js::at(item, name).as_str().filter(|text| !text.is_empty())
}

fn best<'a>(songs: &[&'a Value], title: &str, artist: &str) -> Option<&'a Value> {
    let title = clean(title, true).to_lowercase();
    let artist = clean(artist, false).to_lowercase();
    let same = |song: &Value, name: &str, wanted: &str, bare: bool| {
        clean(text(song, name).unwrap_or_default(), bare).to_lowercase() == wanted
    };
    let titled = |song: &&&'a Value| same(song, "trackName", &title, true);
    songs
        .iter()
        .find(|song| titled(song) && same(song, "artistName", &artist, false))
        .or_else(|| songs.iter().find(titled))
        .or_else(|| songs.first())
        .copied()
}

async fn search(app: &App, wanted: &Wanted<'_>) -> Loaded {
    let (artist, title) = split(&wanted.info.title)
        .unwrap_or_else(|| (clean(&wanted.info.author, false), clean(&wanted.info.title, true)));
    let query = format!("{title} {artist}");
    let query = js::trim(&query);
    log!("debug", "Lyrics", "Searching LRCLIB for: {query}");
    let reply = app
        .net
        .request(&Call::get(format!("https://lrclib.net/api/search?q={}", js::encode_uri_component(query))))
        .await?;
    if let Some(error) = reply.error {
        return Err(error);
    }
    if reply.status != 200 {
        return Err(format!("Unexpected LRCLIB status code: {}", reply.status));
    }
    let songs = if reply.body.is_string() { parse_json(reply.text())? } else { reply.body };
    let songs = songs.as_array().into_iter().flatten().filter(|song| {
        text(song, "trackName").is_some() && text(song, "artistName").is_some() && js::at(song, "instrumental") != true
    });
    let Some(song) = best(&songs.collect::<Vec<_>>(), &title, &artist) else { return Ok(empty()) };
    let name = text(song, "trackName").unwrap_or_default();
    let synced = text(song, "syncedLyrics").map(timed_lines).filter(|lines| !lines.is_empty());
    Ok(match synced {
        Some(lines) => found(name, true, lines),
        None => found(name, false, text(song, "plainLyrics").map(plain_lines).unwrap_or_default()),
    })
}

impl Provider for Lrclib {
    fn lyrics<'a>(&'a self, app: &'a App, wanted: &'a Wanted<'a>) -> Task<'a, Loaded> {
        async move {
            Ok(search(app, wanted).await.unwrap_or_else(|reason| {
                log!("error", "Lyrics", "Failed to fetch lyrics from LRCLIB: {reason}");
                failed(&reason, "fault")
            }))
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_with_an_artist_are_split() {
        let parts = |artist: &str, title: &str| Some((artist.to_owned(), title.to_owned()));
        assert_eq!(split("Rick Astley - Never Gonna (Official Video)"), parts("Rick Astley", "Never Gonna"));
        assert_eq!(split("A – B - C"), parts("A – B", "C"));
        assert_eq!(split("Song"), None);
    }
}
