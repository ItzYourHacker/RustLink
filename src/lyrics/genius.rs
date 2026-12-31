use futures_util::FutureExt;
use lazy_regex::{regex_captures, regex_replace_all};
use serde_json::Value;

use super::{Provider, Wanted, clean, failed, found, plain_lines};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::{Call, parse_json};
use crate::sources::{Loaded, Task, empty};

const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

pub struct Genius;

fn song_path(results: &Value) -> Option<&str> {
    let sections = js::at(results, "response.sections").as_array()?;
    let songs = sections.iter().filter(|section| js::at(section, "type") == "song");
    songs.filter_map(|section| js::at(section, "hits.0.result.path").as_str()).find(|path| !path.is_empty())
}

fn lyrics_html(page: &str) -> Option<String> {
    let script =
        regex_captures!(r"<script[^>]*>\s*window\.__PRELOADED_STATE__\s*=\s*JSON\.parse\((.+?)\);\s*</script>"s, page);
    let (_, literal) = script?;
    let state = js::string_literal(literal)
        .ok_or_else(|| String::from("Invalid or unexpected token"))
        .and_then(|text| parse_json(&text));
    match state {
        Ok(state) => js::at(&state, "songPage.lyricsData.body.html").as_str().map(str::to_owned),
        Err(reason) => {
            log!("debug", "Lyrics", "Failed to parse Genius page state: {reason}");
            None
        }
    }
}

fn decoded(text: &str) -> String {
    regex_replace_all!("&(?:amp|quot|apos|lt|gt|#39|#x27);"i, text, |entity: &str| {
        match entity.to_lowercase().as_str() {
            "&amp;" => "&",
            "&quot;" => "\"",
            "&lt;" => "<",
            "&gt;" => ">",
            _ => "'",
        }
    })
    .into_owned()
}

fn lines(html: &str) -> Vec<Value> {
    let text = regex_replace_all!(r"<br\s*/?>"i, html, "\n");
    let text = regex_replace_all!("<[^>]*>", &text, "");
    plain_lines(&text.split('\n').map(decoded).collect::<Vec<_>>().join("\n"))
}

async fn page(app: &App, url: String, kind: &str) -> Loaded {
    let call =
        Call::get(url).header("User-Agent", AGENT).header("Accept", "application/json, text/html;q=0.9, */*;q=0.8");
    let reply = app.net.request(&call).await?;
    match reply.error {
        Some(error) => Err(error),
        None if reply.status != 200 => Err(format!("Unexpected Genius {kind} status code: {}", reply.status)),
        None => Ok(reply.body),
    }
}

async fn search(app: &App, wanted: &Wanted<'_>) -> Loaded {
    let title = clean(&wanted.info.title, false);
    let author = clean(&wanted.info.author, false);
    let named = author.is_empty() || title.to_lowercase().starts_with(&author.to_lowercase());
    let query = if named { title } else { format!("{title} {author}") };
    log!("debug", "Lyrics", "Searching Genius for: {query}");
    let results =
        page(app, format!("https://genius.com/api/search/multi?q={}", js::encode_uri_component(&query)), "search")
            .await?;
    let results = if results.is_string() { parse_json(results.as_str().unwrap_or_default())? } else { results };
    let Some(path) = song_path(&results) else { return Ok(empty()) };
    let html = page(app, format!("https://genius.com{path}"), "page").await?;
    Ok(lyrics_html(html.as_str().unwrap_or_default()).map_or_else(empty, |html| found("original", false, lines(&html))))
}

impl Provider for Genius {
    fn lyrics<'a>(&'a self, app: &'a App, wanted: &'a Wanted<'a>) -> Task<'a, Loaded> {
        async move {
            Ok(search(app, wanted).await.unwrap_or_else(|reason| {
                log!("error", "Lyrics", "Failed to fetch lyrics from Genius: {reason}");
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
    fn lyrics_come_out_of_the_page_state() {
        let page = r#"<script>
          window.__PRELOADED_STATE__ = JSON.parse('{\"songPage\":{\"lyricsData\":{\"body\":{\"html\":\"<p>It\'s<br/>\\n<a href=\\\"x\\\">b &amp; c</a></p>\"}}}}');
        </script>"#;
        let html = lyrics_html(page).unwrap_or_default();
        assert_eq!(html, "<p>It's<br/>\n<a href=\"x\">b &amp; c</a></p>");
        assert_eq!(lines(&html), plain_lines("It's\nb & c"));
    }
}
