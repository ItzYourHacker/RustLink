use lazy_regex::{regex_is_match, regex_replace_all};
use serde_json::{Value, json};

use crate::app::App;
use crate::js;
use crate::letras::text;
use crate::log;
use crate::net::Call;
use crate::sources::empty;
use crate::track::TrackInfo;

pub async fn meaning(app: &App, track: &TrackInfo, language: &str) -> Value {
    if !regex_is_match!("^[A-Za-z0-9-]+$", language) {
        return empty();
    }
    let (title, author) = (&track.title, &track.author);
    let queries = [
        ("track", format!("{title} (song)"), title),
        ("track", title.clone(), title),
        ("artist", author.clone(), author),
    ];
    for (kind, query, given) in queries {
        if given.is_empty() {
            continue;
        }
        let url = format!(
            "https://{language}.wikipedia.org/w/api.php?action=query&format=json&prop=extracts|description&titles={}&redirects=1&explaintext=1",
            js::encode_uri_component(&query)
        );
        let reply = match app.net.request(&Call::get(url)).await {
            Ok(reply) => reply,
            Err(reason) => {
                log!("debug", "WikipediaMeaning", "Failed to fetch for query \"{query}\": {reason}");
                continue;
            }
        };
        let page = js::at(&reply.body, "query.pages").as_object().and_then(|pages| pages.iter().next());
        let Some((_, page)) = page.filter(|(id, _)| reply.status == 200 && *id != "-1") else { continue };
        let extract = regex_replace_all!(r"<!--[\s\S]*?-->", text(page, "extract").unwrap_or_default(), "");
        let paragraphs: Vec<&str> = js::trim(&extract).split('\n').filter(|line| !js::trim(line).is_empty()).collect();
        if paragraphs.is_empty() {
            continue;
        }
        let name = text(page, "title");
        let path = js::encode_uri_component(&name.unwrap_or(&query).replace(' ', "_"));
        let filled = |text: &str| Some(text.to_owned()).filter(|text| !text.is_empty());
        return json!({
            "loadType": "meaning",
            "data": {
                "title": name,
                "description": text(page, "description"),
                "paragraphs": paragraphs,
                "url": format!("https://{language}.wikipedia.org/wiki/{path}"),
                "translation": null,
                "meaningMeta": {"id": null, "localeId": null, "origin": null, "submittedBy": null, "reviewedBy": null},
                "song": {
                    "title": filled(title).or(name.map(str::to_owned)),
                    "artist": filled(author),
                    "youtubeId": null,
                    "letrasId": null,
                    "artworkUrl": null
                },
                "type": kind
            }
        });
    }
    empty()
}
