use futures_util::FutureExt;
use lazy_regex::{regex_captures, regex_replace_all};
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

use super::{Provider, Wanted, failed, line};
use crate::app::App;
use crate::js;
use crate::letras::{self, SITE, fetch, page_song, text};
use crate::log;
use crate::net::{Call, parse_json};
use crate::sources::{Loaded, Task, empty};

pub struct LetrasMus;

fn cleaned(text: &str) -> String {
    let marks = [
        ("&amp;", "&"),
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&#x27;", "'"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&nbsp;", " "),
    ];
    let text = marks.iter().fold(text.to_owned(), |text, (mark, plain)| text.replace(mark, plain));
    let text = regex_replace_all!(r"\[[^\]]*\]", &text, "");
    let text = regex_replace_all!(r"\([^)]*\)", &text, "");
    js::trim(&text).to_owned()
}

fn normalized(text: &str) -> String {
    let letters = text.to_lowercase().nfd().filter(|c| !('\u{300}'..='\u{36f}').contains(c)).collect::<String>();
    let words = letters.split(|c: char| !c.is_ascii_lowercase() && !c.is_ascii_digit());
    words.filter(|word| !word.is_empty()).collect::<Vec<_>>().join(" ")
}

fn page_lines(html: &str) -> Vec<String> {
    let Some((_, body)) = regex_captures!(r#"<div class="lyric-original[^>]*">([\s\S]*?)</div>"#i, html) else {
        return Vec::new();
    };
    let body = regex_replace_all!(r"<br\s*/?>|</p>"i, body, "\n");
    let body = regex_replace_all!("<[^>]+>", &body, "");
    body.split('\n').map(cleaned).filter(|line| !line.is_empty()).collect()
}

fn translations(html: &str) -> Vec<Value> {
    let found = regex_captures!(r"window\.__translationLanguages\s*=\s*(\[[\s\S]*?\]);"i, html);
    match found.and_then(|(_, list)| parse_json(list).ok()) {
        Some(Value::Array(list)) => list,
        _ => Vec::new(),
    }
}

fn language_code(language: &str) -> String {
    let language = language.to_lowercase().replacen('-', "_", 1);
    let known = ["pt", "en", "es", "de", "fr", "nl"].into_iter().find(|code| language.starts_with(code));
    known.map_or(language, str::to_owned)
}

fn subtitle_lines(subtitle: &str) -> Vec<Value> {
    let Ok(Value::Array(entries)) = parse_json(subtitle) else { return Vec::new() };
    let build = |entry: &Value| {
        let part = |index: usize| entry.get(index).filter(|part| js::truthy(part)).map(js::to_text);
        let seconds = |index: usize| js::parse_float(&part(index)?);
        let text = cleaned(&part(0)?);
        let (start, end) = (seconds(1)?, seconds(2)?);
        (!text.is_empty()).then(|| line(&text, js::round(start * 1000.0), js::round((end - start) * 1000.0).max(0.0)))
    };
    entries.iter().filter_map(build).collect()
}

fn best<'a>(songs: &'a [Value], title: &str, author: &str) -> Option<&'a Value> {
    let (title, author) = (normalized(title), normalized(author));
    let same = |song: &Value, name: &str, wanted: &str| normalized(text(song, name).unwrap_or_default()) == wanted;
    songs
        .iter()
        .find(|song| same(song, "txt", &title) && same(song, "art", &author))
        .or_else(|| songs.iter().find(|song| same(song, "txt", &title)))
        .or_else(|| songs.first())
}

async fn page_url(app: &App, wanted: &Wanted<'_>) -> Result<Option<String>, String> {
    let info = wanted.info;
    if let Some(uri) = info.uri.as_ref().filter(|uri| !uri.is_empty() && info.source_name == "letrasmus") {
        return Ok(Some(uri.clone()));
    }
    let query = format!("{} {}", info.title, info.author);
    let songs = letras::songs(app, js::trim(&query)).await?;
    Ok(best(&songs, &info.title, &info.author).and_then(letras::address))
}

fn answer(name: &str, synced: bool, language: Value, lines: Vec<Value>) -> Value {
    if lines.is_empty() {
        return empty();
    }
    json!({"loadType": "lyrics", "data": {"name": name, "synced": synced, "language": language, "lines": lines}})
}

fn untimed(lines: Vec<String>) -> Vec<Value> {
    lines.iter().map(|text| line(text, 0.0, 0.0)).collect()
}

async fn search(app: &App, wanted: &Wanted<'_>) -> Loaded {
    let Some(url) = page_url(app, wanted).await? else { return Ok(empty()) };
    let Some(html) = fetch(app, &url).await? else { return Ok(empty()) };
    let song = page_song(&html);
    let title = if wanted.info.title.is_empty() { "Unknown" } else { &wanted.info.title };
    let name = text(&song, "Name").unwrap_or(title);

    if let Some(language) = wanted.language {
        let code = language_code(language);
        let entry = translations(&html).into_iter().find(|entry| {
            let known = js::at(entry, "languageCode").as_str().unwrap_or_default();
            (!known.is_empty() && language_code(known) == code) || known.to_lowercase().starts_with(&code)
        });
        let address = entry.as_ref().and_then(|entry| {
            Some(format!(
                "{SITE}/{}/{}/{}",
                text(entry, "url.artist")?,
                text(entry, "url.song")?,
                text(entry, "url.translation")?
            ))
        });
        let Some(address) = address else { return Ok(empty()) };
        let Some(html) = fetch(app, &address).await? else { return Ok(empty()) };
        let language = json!({"requested": language, "resolved": code, "type": "translation"});
        return Ok(answer(name, false, language, untimed(page_lines(&html))));
    }

    let language = json!({"requested": null, "resolved": text(&song, "SongLanguage"), "type": "original"});
    let (id, video) = (js::at(&song, "ID"), js::at(&song, "YoutubeID"));
    if js::truthy(id) && js::truthy(video) {
        let url = format!("{SITE}/api/v2/subtitle/{}/{}/", js::to_text(id), js::to_text(video));
        let reply = app.net.request(&Call::get(url).http1()).await?;
        let body = if reply.body.is_string() { parse_json(reply.text())? } else { reply.body };
        let subtitle = text(&body, "Original.Subtitle").filter(|_| js::at(&body, "status") != "not found");
        let lines = subtitle.filter(|_| reply.status == 200).map(subtitle_lines).unwrap_or_default();
        if !lines.is_empty() {
            return Ok(answer(name, true, language, lines));
        }
    }
    Ok(answer(name, false, language, untimed(page_lines(&html))))
}

impl Provider for LetrasMus {
    fn lyrics<'a>(&'a self, app: &'a App, wanted: &'a Wanted<'a>) -> Task<'a, Loaded> {
        async move {
            Ok(search(app, wanted).await.unwrap_or_else(|reason| {
                log!("error", "Lyrics", "Letras lyrics error: {reason}");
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
    fn pages_give_their_lines() {
        let html = r#"<div class="lyric-original g-1"><p>Ol&#39;á [x]<br/>mundo (2x)</p><p>&nbsp;</p><p>Fim</p></div>"#;
        assert_eq!(page_lines(html), ["Ol'á", "mundo", "Fim"]);
        assert_eq!(normalized("  Ação & Reação!"), "acao reacao");
        assert_eq!(language_code("pt-BR"), "pt");
    }

    #[test]
    fn subtitles_are_timed_in_milliseconds() {
        let lines = subtitle_lines(r#"[["Oi","1.5","2.25"],["","1","2"],["x","a","2"]]"#);
        assert_eq!(lines, [line("Oi", 1500.0, 750.0)]);
    }
}
