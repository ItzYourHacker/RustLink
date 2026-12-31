use indexmap::IndexSet;
use lazy_regex::regex::RegexBuilder;
use lazy_regex::{regex, regex_captures, regex_replace, regex_replace_all};
use serde_json::{Value, json};

use crate::app::App;
use crate::js;
use crate::letras::{self, fetch, page_song, text};
use crate::log;
use crate::matching::{self, Options};
use crate::net::parse_json;
use crate::sources::{Loaded, empty};
use crate::track::{TrackInfo, number};
use crate::translate;

const SITE_LANGUAGE: &str = "pt";
const SEARCH_LIMIT: usize = 12;

fn cleaned(text: &str) -> String {
    let text = regex_replace_all!(r"\s*\([^)]*\)", text, " ");
    let text = regex_replace_all!(r"\s*\[[^\]]*\]", &text, " ");
    let text = regex_replace_all!(
        r"(?-u:\b)(official|video|audio|mv|visualizer|live|session|ao vivo|lyric|lyrics|hd|4k|remix|edit|cover|acoustic|instrumental)(?-u:\b)"i,
        &text,
        " "
    );
    let text = regex_replace_all!(r"feat\.?"i, &text, " ");
    let text = regex_replace_all!(r"ft\.?"i, &text, " ");
    let words = text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').filter(|word| !word.is_empty());
    words.collect::<Vec<_>>().join(" ")
}

fn queries(title: &str, author: &str) -> IndexSet<String> {
    let mut queries = IndexSet::new();
    let mut add = |parts: &[&str]| {
        let query =
            parts.iter().map(|part| cleaned(part)).filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ");
        if !query.is_empty() {
            queries.insert(query);
        }
    };
    let (clean_title, clean_author) = (cleaned(title), cleaned(author));
    add(&[&clean_title, &clean_author]);
    add(&[&clean_title]);
    if let Some((left, right)) = title.split_once(" - ") {
        let (left, right) = (cleaned(left), cleaned(right));
        if !right.is_empty() {
            add(&[&right, if clean_author.is_empty() { &left } else { &clean_author }]);
            add(&[&right]);
            add(&[&right, &left]);
        }
    }
    if let Some((left, right)) = title.split_once(" | ") {
        let (left, right) = (cleaned(left), cleaned(right));
        add(&[&left]);
        add(&[&right]);
        if !left.is_empty() {
            add(&[&left, &clean_author]);
        }
    }
    if !author.is_empty() && title.to_lowercase().contains(&author.to_lowercase()) {
        let pattern = RegexBuilder::new(author).case_insensitive(true).build();
        let stripped = pattern.map_or_else(|_| cleaned(title), |pattern| cleaned(&pattern.replace_all(title, "")));
        if !stripped.is_empty() {
            add(&[&stripped, &clean_author]);
            add(&[&stripped]);
        }
    }
    if !clean_author.is_empty() {
        add(&[&clean_title, &clean_author]);
        add(&[&clean_author]);
    }
    queries
}

fn decoded(text: &str) -> String {
    let marks = [
        ("&amp;", "&"),
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&#x27;", "'"),
        ("&#X27;", "'"),
        ("&lt;", "<"),
        ("&gt;", ">"),
    ];
    let text = marks.iter().fold(text.to_owned(), |text, (mark, plain)| text.replace(mark, plain));
    let letter = |digits: &str, radix: u32| u32::from_str_radix(digits, radix).ok().and_then(char::from_u32);
    let text = regex_replace_all!("&#([0-9]+);", &text, |all: &str, code: &str| {
        letter(code, 10).map_or_else(|| all.to_owned(), String::from)
    });
    let text = regex_replace_all!("&#x([0-9a-f]+);"i, &text, |all: &str, code: &str| {
        letter(code, 16).map_or_else(|| all.to_owned(), String::from)
    });
    text.into_owned()
}

fn without_tags(html: &str) -> String {
    regex_replace_all!("<[^>]+>", html, "").into_owned()
}

fn paragraph(html: &str) -> Option<String> {
    let text = decoded(&without_tags(&regex_replace_all!(r"<br\s*/?>"i, html, "\n")));
    let lines: Vec<&str> = text.split('\n').map(js::trim).filter(|line| !line.is_empty()).collect();
    (!lines.is_empty()).then(|| lines.join(" "))
}

fn page_meaning(html: &str) -> (Option<String>, Vec<String>) {
    let Some((_, block)) = regex_captures!(r#"<div class="lyric-meaning[^>]*">([\s\S]*?)</div>"#i, html) else {
        return (None, Vec::new());
    };
    let title =
        regex_captures!(r"<h3[^>]*>([\s\S]*?)</h3>"i, block).map(|(_, title)| title).filter(|title| !title.is_empty());
    let title = title.map(|title| decoded(&without_tags(title)));
    let block = regex_replace!(r"<h3[^>]*>[\s\S]*?</h3>"i, block, "");
    let marked = regex!(r"<p[^>]*>([\s\S]*?)</p>"i).captures_iter(&block);
    let mut paragraphs: Vec<String> = marked.filter_map(|found| paragraph(&found[1])).collect();
    if paragraphs.is_empty() {
        paragraphs.extend(paragraph(&block));
    }
    (title, paragraphs)
}

fn page_property(html: &str, property: &str) -> Option<String> {
    let after = format!(r#"<meta[^>]+property=["']{property}["'][^>]+content=["']([^"']+)["'][^>]*>"#);
    let before = format!(r#"<meta[^>]+content=["']([^"']+)[^>]+property=["']{property}["'][^>]*>"#);
    [after, before].iter().find_map(|pattern| {
        let pattern = RegexBuilder::new(pattern).case_insensitive(true).build().ok()?;
        Some(decoded(&pattern.captures(html)?[1]))
    })
}

fn page_credits(html: &str) -> Value {
    let found = regex_captures!(r"_omq\.push\(\['ui/lyric',\s*(\{[\s\S]*?\})\s*,\s*(\{[\s\S]*?\})\s*,"i, html);
    found.and_then(|(_, _, credits)| parse_json(credits).ok()).unwrap_or_default()
}

fn candidate(title: &str, author: &str, length: f64, uri: &str) -> Value {
    let or = |text: &str| if text.is_empty() { String::from("Unknown") } else { text.to_owned() };
    json!({"info": {"title": or(title), "author": or(author), "length": number(length), "uri": uri, "sourceName": "letrasmus"}})
}

async fn candidates(app: &App, track: &TrackInfo) -> Vec<Value> {
    if let Some(uri) = track.uri.as_deref().filter(|uri| !uri.is_empty() && track.source_name == "letrasmus") {
        return vec![candidate(&track.title, &track.author, track.length, uri)];
    }
    let mut found = Vec::new();
    for query in queries(&track.title, &track.author) {
        let songs = letras::songs(app, &query).await.unwrap_or_default();
        let build = |song: &Value| {
            let field = |name: &str| text(song, name).unwrap_or_default();
            Some(candidate(field("txt"), field("art"), 0.0, &letras::address(song)?))
        };
        found = songs.iter().filter_map(build).take(SEARCH_LIMIT).collect();
        if !found.is_empty() {
            break;
        }
    }
    let target = TrackInfo { title: cleaned(&track.title), author: cleaned(&track.author), ..track.clone() };
    let best = matching::best(&found, &target, &Options::default()).map(|best| js::at(best, "info.uri").clone());
    if let Some(index) = found.iter().position(|item| Some(js::at(item, "info.uri")) == best.as_ref()) {
        let best = found.remove(index);
        found.insert(0, best);
    }
    found
}

async fn translation(app: &App, paragraphs: &[String], title: Option<&str>, about: Option<&str>, to: &str) -> Loaded {
    let one = |value: Option<&str>| {
        let value = value.map(decoded);
        async move {
            match value {
                Some(value) => translate::text(app, &value, SITE_LANGUAGE, to).await.map(Some),
                None => Ok(None),
            }
        }
    };
    let paragraphs: Vec<String> = paragraphs.iter().map(|value| decoded(value)).collect();
    let (paragraphs, title, about) =
        tokio::try_join!(translate::many(app, &paragraphs, SITE_LANGUAGE, to), one(title), one(about))?;
    Ok(json!({
        "language": {"source": SITE_LANGUAGE, "target": to},
        "title": title,
        "description": about,
        "paragraphs": paragraphs
    }))
}

pub async fn meaning(app: &App, track: &TrackInfo, language: &str) -> Loaded {
    for candidate in candidates(app, track).await {
        let info = js::at(&candidate, "info");
        let uri = text(info, "uri").unwrap_or_default();
        let url = format!("{}/significado.html", uri.strip_suffix('/').unwrap_or(uri));
        let Some(html) = fetch(app, &url).await? else { continue };
        let (title, paragraphs) = page_meaning(&html);
        if paragraphs.is_empty() {
            continue;
        }
        let about = page_property(&html, "og:description");
        let translated = translation(app, &paragraphs, title.as_deref(), about.as_deref(), language).await;
        let translated = translated.unwrap_or_else(|reason| {
            log!("warn", "Meaning", "Translate failed: {reason}");
            Value::Null
        });
        let (song, credits) = (page_song(&html), page_credits(&html));
        let or_null = |value: &Value, name: &str| Some(js::at(value, name)).filter(|value| js::truthy(value)).cloned();
        return Ok(json!({
            "loadType": "meaning",
            "data": {
                "title": title.filter(|title| !title.is_empty()).or_else(|| page_property(&html, "og:title")),
                "description": about,
                "paragraphs": paragraphs,
                "translation": translated,
                "url": url,
                "type": "track",
                "meaningMeta": {
                    "id": or_null(&credits, "ID"),
                    "localeId": or_null(&credits, "LocaleID"),
                    "origin": or_null(&credits, "Origin"),
                    "submittedBy": null,
                    "reviewedBy": null
                },
                "song": {
                    "title": or_null(&song, "Name").or_else(|| or_null(info, "title")),
                    "artist": or_null(&song, "Artist").or_else(|| or_null(info, "author")),
                    "youtubeId": or_null(&song, "YoutubeID"),
                    "letrasId": or_null(&song, "ID"),
                    "artworkUrl": page_property(&html, "og:image")
                }
            }
        }));
    }
    Ok(empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meanings_are_read_from_the_page() {
        let html = r#"<meta property="og:title" content="A &amp; B"/><div class="lyric-meaning x"><h3>T&#237;tulo</h3><p>Um<br/>dois</p><p> </p></div>"#;
        assert_eq!(page_meaning(html), (Some(String::from("Título")), vec![String::from("Um dois")]));
        assert_eq!(page_property(html, "og:title").as_deref(), Some("A & B"));
    }

    #[test]
    fn searches_go_from_exact_to_loose() {
        let shown = queries("Daft Punk - One More Time (Official Video)", "Daft Punk");
        let expected = [
            "Da Punk One More Time Da Punk",
            "Da Punk One More Time",
            "One More Time Da Punk",
            "One More Time",
            "Da Punk",
        ];
        assert_eq!(shown.iter().map(String::as_str).collect::<Vec<_>>(), expected);
    }
}
